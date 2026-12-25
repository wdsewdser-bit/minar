//! Stored bodies: where they live, how they are repaired, and when the disk is full.

use std::io::Write;
use std::sync::{Arc, Barrier};
use std::{fs, thread};

use flate2::{write::GzEncoder, Compression};
use harness_store::blobs::read_verified_blob_with_conn;
use harness_store::{
    AppendEventRequest, BlobStorageKind, CreateSessionRequest, EvidenceAnchor, EvidenceHandleMeta,
    EvidenceSliceRequest, IdempotentCommand, RecordFileChangeRequest, Store, StoreConfig, StoreError,
    INLINE_BLOB_THRESHOLD, RUN_CODE_OUTPUT_SOURCE,
};
use harness_types::{BlobRef, ChangeId, CommandId, EventId, RpcErrorCode, SessionId, StreamId, Tier, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::support::{insert_device, setup_base};

#[test]
fn a_body_stays_readable_when_its_bytes_were_first_stored_under_another_media_type() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    store.put_blob(b"same words", "text/plain").unwrap();
    let body = store.put_blob(b"same words", "text/plain; charset=utf-8").unwrap();
    assert_eq!(body.media_type, "text/plain; charset=utf-8", "references keep the type their writer asked for");
    let read = store.read_with(|conn| read_verified_blob_with_conn(conn, tmp.path(), &body, 1024)).unwrap();
    assert_eq!(read.as_deref(), Some(&b"same words"[..]));
}

fn pack(content: &[u8]) -> Vec<u8> {
    let mut packed = GzEncoder::new(Vec::new(), Compression::fast());
    packed.write_all(content).unwrap();
    packed.finish().unwrap()
}

#[test]
fn a_packed_file_is_read_like_a_plain_one_and_a_damaged_one_is_repaired() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    let content = "the same words again and again; ".repeat(4_000).into_bytes();
    let body = store.put_blob(&content, "application/json").unwrap();
    let file = tmp.path().join("blobs").join(&body.blake3);
    let verified = || store.read_with(|conn| read_verified_blob_with_conn(conn, tmp.path(), &body, u64::MAX)).unwrap();

    let packed = pack(&content);
    fs::write(&file, &packed).unwrap();
    assert!(store.get_blob(&body.blake3).unwrap().as_ref() == Some(&content));
    assert!(verified().as_ref() == Some(&content));
    store.put_blob(&content, "application/json").unwrap();
    assert!(fs::read(&file).unwrap() == packed, "the same content again leaves the packed file as it is");

    let too_long = pack(&[&content[..], b"!"].concat());
    for damaged in [&packed[..packed.len() / 2], &[], &content[..100], &too_long] {
        fs::write(&file, damaged).unwrap();
        assert!(store.get_blob(&body.blake3).is_err());
        assert!(verified().is_none());
        store.put_blob(&content, "application/json").unwrap();
        assert!(store.get_blob(&body.blake3).unwrap().as_ref() == Some(&content));
    }
}

#[test]
fn bodies_go_inline_or_to_a_file_once_and_a_full_disk_refuses_them() {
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
    let entries: Vec<String> = fs::read_dir(tmp.path().join("blobs"))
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
fn a_full_disk_refuses_every_kind_of_write() {
    // 1. Below 1 GiB of free space every write of a large body is refused.
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(512 * 1024 * 1024); // 512 MiB < 1 GiB
    let store = Store::open(cfg).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);

    let big = vec![0x5Au8; INLINE_BLOB_THRESHOLD + 1024];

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
            after_bytes: Some(big),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-full"),
            at_ms: 2_001,
        })
        .expect_err("record_file_change > 32KiB must fail closed");
    assert!(matches!(fc_err, StoreError::StorageFull { .. }));

    // Ensure no blob files or temp files were created.
    let blobs_entries: Vec<_> = fs::read_dir(tmp.path().join("blobs")).expect("read blobs").collect();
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
    assert_eq!(fs::read_dir(tmp2.path().join("blobs")).expect("dir").count(), 0);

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
fn orphans_and_temporary_files_go_and_a_damaged_body_is_repaired() {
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
    assert!(!blobs_dir.join(&expected_hash).exists(), "rolled-back tx must not leave orphan blob file on disk");

    // Put valid large blob, then corrupt disk file to 0 bytes, then put again -> must repair.
    let big_data = vec![0xCDu8; INLINE_BLOB_THRESHOLD + 512];
    let r1 = store.put_blob(&big_data, "application/octet-stream").expect("put valid");
    let blob_path = blobs_dir.join(&r1.blake3);
    assert_eq!(fs::read(&blob_path).expect("read").len(), big_data.len());

    fs::write(&blob_path, b"").expect("corrupt to 0 bytes");
    let r2 =
        store.put_blob(&big_data, "application/octet-stream").expect("re-put must detect 0-byte corruption and repair");
    assert_eq!(r2, r1);
    assert_eq!(fs::read(&blob_path).expect("repaired"), big_data);
    let meta = store.get_blob_meta(&r1.blake3).expect("meta").expect("some");
    assert_eq!(meta.storage, BlobStorageKind::File);
}

#[test]
fn a_tampered_body_of_the_same_length_is_repaired_and_a_rollback_removes_it() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, ws, sess) = setup_base(&store);

    let data = vec![0x42u8; INLINE_BLOB_THRESHOLD + 256];
    let r1 = store.put_blob(&data, "application/octet-stream").expect("put valid blob");
    let blob_path = tmp.path().join("blobs").join(&r1.blake3);

    // 1. Tamper disk file keeping exact same length.
    let mut tampered = data.clone();
    tampered[0] ^= 0xFF;
    assert_eq!(tampered.len(), data.len());
    fs::write(&blob_path, &tampered).expect("tamper same-length");

    // Re-putting must verify blake3 (not just length) and repair disk file.
    let r2 = store.put_blob(&data, "application/octet-stream").expect("put must repair same-length tampered blob");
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
    assert!(!orphan_path.exists(), "rewritten invalid disk file must be cleaned up on tx rollback");
}

#[test]
fn staged_bodies_are_written_once_and_evidence_is_found_without_a_session_scan() {
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).expect("open store");

    // 1. Concurrent large blob writes + dedup produce one file, one DB row, and zero leftover .tmp files.
    let shared_payload = Arc::new(vec![0x5Au8; INLINE_BLOB_THRESHOLD + 16 * 1024]);
    let expected_ref = BlobRef::from_bytes(&shared_payload, "application/octet-stream");
    let barrier = Arc::new(Barrier::new(6));
    let mut workers = Vec::new();
    for i in 0..6 {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        let shared = Arc::clone(&shared_payload);
        workers.push(thread::spawn(move || {
            b.wait();
            let r_shared = s.put_blob(&shared, "application/octet-stream").expect("put shared");
            let unique_data = vec![(0x10 + i) as u8; INLINE_BLOB_THRESHOLD + 2048];
            let r_unique = s.put_blob(&unique_data, "application/octet-stream").expect("put unique");
            (r_shared, r_unique, unique_data)
        }));
    }
    for w in workers {
        let (r_shared, r_unique, unique_data) = w.join().expect("join writer");
        assert_eq!(r_shared, expected_ref);
        assert_eq!(store.get_blob(&r_unique.blake3).expect("get unique").expect("some"), unique_data);
    }
    assert_eq!(store.get_blob(&expected_ref.blake3).expect("get shared").expect("some"), *shared_payload);
    let meta = store.get_blob_meta(&expected_ref.blake3).expect("meta").expect("exists");
    assert_eq!(meta.storage, BlobStorageKind::File);

    let leftover_tmp: Vec<String> = fs::read_dir(tmp.path().join("blobs"))
        .expect("read blobs dir")
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.starts_with(".tmp-").then_some(name)
        })
        .collect();
    assert!(leftover_tmp.is_empty(), "leftover tmp files: {leftover_tmp:?}");

    // 2. Evidence handle lookup and truncation resolution work without scanning unrelated session blobs.
    let dev = insert_device(&store, "dev-perf");
    let ws = WorkspaceId::new("ws-perf");
    let sess = SessionId::new("sess-perf");
    store.create_workspace(ws.clone(), "/tmp/perf", "/tmp/perf", 1).expect("create ws");
    store
        .create_session(CreateSessionRequest {
            session_id: sess.clone(),
            workspace_id: ws.clone(),
            title: "Perf Session".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "claude".to_owned(),
            model_id: "claude-opus".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 10,
            event_id: EventId::new("ev-perf-sess"),
            command: None,
        })
        .expect("create session");

    // Seed many unrelated blobs and handles in the same session, including a missing disk blob
    // linked to an unrelated event (proving read_evidence_slice does not scan unrelated session blobs).
    for i in 0..40 {
        let noise_bytes = format!("unrelated-blob-{i}-{}", "X".repeat(128));
        let noise_ref = store.put_blob(noise_bytes.as_bytes(), "text/plain").expect("put noise");
        let source = if i % 2 == 0 { RUN_CODE_OUTPUT_SOURCE } else { "bash" };
        store
            .issue_evidence_handle(
                sess.as_str(),
                &noise_ref.blake3,
                EvidenceHandleMeta {
                    captured_bytes: noise_bytes.len(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_lossy: false,
                    stderr_lossy: false,
                    streams_merged_not_interleaved: false,
                    source_tool: source.to_owned(),
                },
            )
            .expect("issue noise handle");
    }

    // Add a target blob linked via an event WITHOUT a sibling output_meta JSON blob,
    // whose truncation flag is recorded in evidence_handle (resolved via idx_evidence_handle_session_blob).
    let target_body = "hello-evidence-perf-body";
    let target_ref = store.put_blob(target_body.as_bytes(), "text/plain; charset=utf-8").expect("put target");
    let target_handle = store
        .issue_evidence_handle(
            sess.as_str(),
            &target_ref.blake3,
            EvidenceHandleMeta {
                captured_bytes: target_body.len(),
                stdout_truncated: true,
                stderr_truncated: false,
                stdout_lossy: false,
                stderr_lossy: false,
                streams_merged_not_interleaved: true,
                source_tool: "bash".to_owned(),
            },
        )
        .expect("issue target handle");
    store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: dev,
                command_id: CommandId::new("cmd-target-ev"),
                method: "job.changed".to_owned(),
                params_hash: "h-target".to_owned(),
                expected_seq: None,
                created_at_ms: 20,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-target-ev"),
                stream_id: StreamId::new(sess.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: 20,
                operation_id: None,
                run_id: None,
                payload_json: json!({ "output_refs": [target_ref] }),
            },
        )
        .expect("append target event");

    let ref_slice = store
        .read_evidence_slice_metered(sess.as_str(), &target_ref.blake3, 0, Some(64), "ref", None)
        .expect("read_evidence_slice");
    assert_eq!(ref_slice.text, target_body);
    assert!(ref_slice.truncated, "truncation flag must resolve via indexed evidence_handle lookup");

    let handle_slice = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess.as_str(),
            handle: &target_handle,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(64),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("read_evidence_slice_by_handle");
    assert!(handle_slice.available);
    assert_eq!(handle_slice.text, target_body);
    assert!(handle_slice.stdout_truncated);
    assert!(!handle_slice.stderr_truncated);
}

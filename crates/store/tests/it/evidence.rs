//! Slices of stored tool output.

use harness_store::{
    AppendEventRequest, CreateSessionRequest, EvidenceSlice, IdempotentCommand, Store, StoreConfig, StoreError,
};
use harness_types::{CommandId, EventId, SessionId, StreamId, Tier};
use serde_json::json;
use tempfile::TempDir;

use crate::support::setup_base;

fn read_slice(
    store: &Store,
    session: &str,
    hash: &str,
    offset: usize,
    limit: Option<usize>,
) -> Result<EvidenceSlice, StoreError> {
    store.read_evidence_slice_metered(session, hash, offset, limit, "ref", None)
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
    assert!(!read_slice(&store, sess_a.as_str(), &shared.blake3, 0, None).unwrap().truncated);
    assert!(read_slice(&store, sess_b.as_str(), &shared.blake3, 0, None).unwrap().truncated);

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
    let s1 = read_slice(&store, sess_a.as_str(), &body_ref.blake3, 0, Some(11)).expect("slice s1");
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
    let s2 = read_slice(&store, sess_a.as_str(), &body_ref.blake3, s1.offset + s1.len, Some(11)).expect("slice s2");
    assert_eq!(s2.offset, 10);
    assert_eq!(s2.len, 9);
    assert_eq!(s2.text, "好世界");
    assert!(!s2.eof);

    // Continue from 19 to end -> "🚀suffix", eof=true.
    let s3 = read_slice(&store, sess_a.as_str(), &body_ref.blake3, s2.offset + s2.len, Some(100)).expect("slice s3");
    assert_eq!(s3.offset, 19);
    assert_eq!(s3.len, 10);
    assert_eq!(s3.text, "🚀suffix");
    assert!(s3.eof);
    assert!(!s3.clipped);

    // Unaligned start offset inside 4-byte emoji "🚀" (bytes 19..23): offset=21 snaps back to 19 without cutting char.
    let s_unaligned =
        read_slice(&store, sess_a.as_str(), &body_ref.blake3, 21, Some(4)).expect("unaligned start slice");
    assert_eq!(s_unaligned.offset, 19);
    assert_eq!(s_unaligned.len, 4);
    assert_eq!(s_unaligned.text, "🚀");

    // 2. Out-of-bounds offset rejected
    let oob_eq = read_slice(&store, sess_a.as_str(), &body_ref.blake3, utf8_body.len(), Some(10))
        .expect_err("offset == total_len must fail");
    assert!(oob_eq.to_string().contains("OUT_OF_BOUNDS"));
    let oob_gt = read_slice(&store, sess_a.as_str(), &body_ref.blake3, utf8_body.len() + 50, Some(10))
        .expect_err("offset > total_len must fail");
    assert!(oob_gt.to_string().contains("OUT_OF_BOUNDS"));

    // 3. Cross-session unreadable, and error does not leak whether blob exists
    let cross_err = read_slice(&store, sess_b.as_str(), &body_ref.blake3, 0, Some(10))
        .expect_err("session B must not read session A evidence");
    let missing_ref_err = read_slice(
        &store,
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
        read_slice(&store, sess_a.as_str(), &big_ref.blake3, 0, Some(20_000)).expect("read clipped slice");
    assert!(clipped_slice.clipped);
    assert_eq!(clipped_slice.len, 8192);
    assert_eq!(clipped_slice.total_len, 40_000);
    assert!(clipped_slice.truncated);
    assert!(!clipped_slice.eof);

    // 5. Disk blob corruption (is_valid_disk_blob fails) and deletion
    let disk_path = tmp.path().join("blobs").join(&big_ref.blake3);
    assert!(disk_path.exists());
    std::fs::write(&disk_path, "B".repeat(40_000)).expect("corrupt disk blob bytes");
    let corrupt_err = read_slice(&store, sess_a.as_str(), &big_ref.blake3, 0, Some(100))
        .expect_err("corrupted disk blob must fail is_valid_disk_blob");
    assert!(corrupt_err.to_string().contains("EVIDENCE_BLOB_CORRUPTED"), "unexpected error: {corrupt_err}");

    std::fs::remove_file(&disk_path).expect("delete disk blob file");
    let missing_file_err =
        read_slice(&store, sess_a.as_str(), &big_ref.blake3, 0, Some(100)).expect_err("deleted disk blob must fail");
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

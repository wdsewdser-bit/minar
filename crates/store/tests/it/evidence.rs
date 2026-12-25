//! Slices of stored tool output, by content hash and by handle.

use harness_store::{
    AppendEventRequest, CreateSessionRequest, EvidenceAnchor, EvidenceHandleMeta, EvidenceSlice, EvidenceSliceRequest,
    HandleEvidenceSlice, IdempotentCommand, Store, StoreConfig, StoreError,
};
use harness_types::{BlobRef, CommandId, DeviceId, EventId, SessionId, StreamId, Tier};
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::support::setup_base;

/// "prefix:" is bytes 0..7, 你 7..10, 好 10..13, 世 13..16, 界 16..19, 🚀 19..23, "suffix" 23..29.
const UTF8_BODY: &str = "prefix:你好世界🚀suffix";
/// Above 32 KiB a blob is a file and not a row.
const FILE_BODY_BYTES: usize = 40_000;

/// Two sessions of one workspace.
struct Fixture {
    store: Store,
    device: DeviceId,
    owner: SessionId,
    stranger: SessionId,
    /// Last, so that the database is closed before the directory is deleted.
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let mut cfg = StoreConfig::new(tmp.path());
        cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(cfg).expect("open store");
        let (device, workspace, owner) = setup_base(&store);
        let stranger = SessionId::new("sess-stranger");
        store
            .create_session(CreateSessionRequest {
                session_id: stranger.clone(),
                workspace_id: workspace,
                title: "Session B".to_owned(),
                baseline_tier: Tier::Med,
                backend_id: "claude".to_owned(),
                model_id: "claude-opus".to_owned(),
                features_json: json!({}),
                policy_json: json!({}),
                settings_json: json!({}),
                created_at_ms: 1005,
                event_id: EventId::new("ev-stranger-created"),
                command: None,
            })
            .expect("create the second session");
        Self { tmp, store, device, owner, stranger }
    }

    fn text(&self, body: &str) -> BlobRef {
        self.store.put_blob(body.as_bytes(), "text/plain; charset=utf-8").expect("put text")
    }

    fn json(&self, value: &Value) -> BlobRef {
        self.store.put_blob(&serde_json::to_vec(value).unwrap(), "application/json").expect("put metadata")
    }

    /// Records a finished job whose output is `refs`. A session may read what its own jobs name.
    fn job_output(&self, session: &SessionId, name: &str, refs: &[&BlobRef]) {
        self.store
            .append_event_idempotent(
                IdempotentCommand {
                    device_id: self.device.clone(),
                    command_id: CommandId::new(format!("cmd-{name}")),
                    method: "job.changed".to_owned(),
                    params_hash: format!("hash-{name}"),
                    expected_seq: None,
                    created_at_ms: 1010,
                },
                AppendEventRequest {
                    event_id: EventId::new(format!("ev-{name}")),
                    stream_id: StreamId::new(session.as_str()),
                    event_type: "job.changed".to_owned(),
                    event_version: 1,
                    at_ms: 1010,
                    operation_id: None,
                    run_id: None,
                    payload_json: json!({"job_id": name, "kind": "exec", "state": "succeeded", "output_refs": refs}),
                },
            )
            .expect("append job.changed");
    }

    /// The UTF-8 text as the complete output of a job of `owner`.
    fn utf8_output(&self) -> BlobRef {
        let body = self.text(UTF8_BODY);
        let meta = self.json(&json!({
            "job_id": "job-utf8",
            "output_ref": body,
            "max_capture_bytes": 1_048_576,
            "stdout_truncated": false,
            "stderr_truncated": false,
        }));
        self.job_output(&self.owner, "job-utf8", &[&body, &meta]);
        body
    }

    /// A blob file as the truncated output of a job of `owner`.
    fn truncated_file_output(&self) -> BlobRef {
        let body = self.text(&"A".repeat(FILE_BODY_BYTES));
        let meta = self.json(&json!({
            "job_id": "job-file",
            "output_ref": body,
            "max_capture_bytes": FILE_BODY_BYTES,
            "stdout_truncated": true,
            "stderr_truncated": false,
        }));
        self.job_output(&self.owner, "job-file", &[&body, &meta]);
        body
    }

    fn blob_file(&self, blob: &BlobRef) -> std::path::PathBuf {
        self.tmp.path().join("blobs").join(&blob.blake3)
    }

    fn slice(
        &self,
        session: &SessionId,
        hash: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<EvidenceSlice, StoreError> {
        self.store.read_evidence_slice_metered(session.as_str(), hash, offset, limit, "ref", None)
    }

    fn handle(&self, blob: &BlobRef, meta: EvidenceHandleMeta) -> String {
        self.store.issue_evidence_handle(self.owner.as_str(), &blob.blake3, meta).expect("issue handle")
    }

    fn slice_by_handle(
        &self,
        session: &SessionId,
        handle: &str,
        (anchor, offset, limit): (EvidenceAnchor, usize, Option<usize>),
        max_handle_bytes: Option<usize>,
    ) -> Result<HandleEvidenceSlice, StoreError> {
        self.store.read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: session.as_str(),
            handle,
            anchor,
            offset,
            limit,
            caller: "classic",
            max_handle_bytes,
            max_session_bytes: None,
        })
    }

    fn metered_bytes(&self) -> usize {
        let meter = self.store.evidence_read_meter(self.owner.as_str()).unwrap().unwrap();
        usize::try_from(meter["total_bytes"].as_u64().unwrap()).unwrap()
    }
}

/// Output of bash that was captured completely.
fn complete_capture(captured_bytes: usize) -> EvidenceHandleMeta {
    EvidenceHandleMeta {
        captured_bytes,
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_lossy: false,
        stderr_lossy: false,
        streams_merged_not_interleaved: false,
        source_tool: "bash".to_owned(),
    }
}

#[test]
fn metadata_of_another_session_says_nothing_about_the_same_bytes() {
    let fx = Fixture::new();
    let shared = fx.store.put_blob(b"same output", "text/plain").unwrap();
    let truncated = fx.json(&json!({"output_ref": shared, "truncated": true}));
    fx.job_output(&fx.owner, "job-a", &[&shared]);
    fx.job_output(&fx.stranger, "job-b", &[&shared, &truncated]);
    assert!(!fx.slice(&fx.owner, &shared.blake3, 0, None).unwrap().truncated);
    assert!(fx.slice(&fx.stranger, &shared.blake3, 0, None).unwrap().truncated);
}

#[test]
fn a_slice_starts_and_ends_at_whole_characters() {
    let fx = Fixture::new();
    let body = fx.utf8_output();
    let read = |offset, limit| fx.slice(&fx.owner, &body.blake3, offset, Some(limit)).expect("slice");

    // 0..11 ends inside 好 and goes back to byte 10.
    let first = read(0, 11);
    assert_eq!(first.blob_ref, body.blake3);
    assert_eq!(first.offset, 0);
    assert_eq!(first.len, 10);
    assert_eq!(first.total_len, UTF8_BODY.len());
    assert_eq!(first.text, "prefix:你");
    assert!(!first.eof);
    assert!(!first.truncated);
    assert!(!first.clipped);
    assert_eq!(first.content_type, "text/plain; charset=utf-8");

    // 10..21 ends inside 🚀 and goes back to byte 19.
    let second = read(first.offset + first.len, 11);
    assert_eq!(second.offset, 10);
    assert_eq!(second.len, 9);
    assert_eq!(second.text, "好世界");
    assert!(!second.eof);

    let last = read(second.offset + second.len, 100);
    assert_eq!(last.offset, 19);
    assert_eq!(last.len, 10);
    assert_eq!(last.text, "🚀suffix");
    assert!(last.eof);
    assert!(!last.clipped);

    // 21 is inside 🚀: the slice starts at byte 19 and holds the character.
    let unaligned = read(21, 4);
    assert_eq!(unaligned.offset, 19);
    assert_eq!(unaligned.len, 4);
    assert_eq!(unaligned.text, "🚀");
}

#[test]
fn an_offset_at_or_behind_the_end_is_out_of_bounds() {
    let fx = Fixture::new();
    let body = fx.utf8_output();
    for offset in [UTF8_BODY.len(), UTF8_BODY.len() + 50] {
        let error = fx.slice(&fx.owner, &body.blake3, offset, Some(10)).expect_err("nothing to read there");
        assert!(error.to_string().contains("OUT_OF_BOUNDS"), "{error}");
    }
}

#[test]
fn another_session_cannot_tell_whether_a_blob_exists() {
    let fx = Fixture::new();
    let body = fx.utf8_output();
    let foreign = fx.slice(&fx.stranger, &body.blake3, 0, Some(10)).expect_err("evidence of another session");
    let missing = fx.slice(&fx.stranger, &"0".repeat(64), 0, Some(10)).expect_err("no such blob");
    assert_eq!(foreign.to_string(), missing.to_string());
}

#[test]
fn a_slice_is_clipped_at_8_kib_and_says_that_the_capture_was_truncated() {
    let fx = Fixture::new();
    let body = fx.truncated_file_output();
    let slice = fx.slice(&fx.owner, &body.blake3, 0, Some(20_000)).expect("clipped slice");
    assert!(slice.clipped);
    assert_eq!(slice.len, 8192);
    assert_eq!(slice.total_len, FILE_BODY_BYTES);
    assert!(slice.truncated);
    assert!(!slice.eof);
}

#[test]
fn a_changed_or_deleted_blob_file_is_an_error() {
    let fx = Fixture::new();
    let body = fx.truncated_file_output();
    let file = fx.blob_file(&body);
    assert!(file.exists());

    std::fs::write(&file, "B".repeat(FILE_BODY_BYTES)).expect("change the blob file");
    let changed = fx.slice(&fx.owner, &body.blake3, 0, Some(100)).expect_err("the bytes do not match the hash");
    assert!(changed.to_string().contains("EVIDENCE_BLOB_CORRUPTED"), "unexpected error: {changed}");

    std::fs::remove_file(&file).expect("delete the blob file");
    let deleted = fx.slice(&fx.owner, &body.blake3, 0, Some(100)).expect_err("the file is gone");
    assert!(matches!(deleted, StoreError::NotFound { entity: "blob_file", .. }), "unexpected error: {deleted:?}");
}

#[test]
fn a_tail_slice_starts_at_a_whole_character() {
    let fx = Fixture::new();
    let body = fx.text(UTF8_BODY);
    let meta = EvidenceHandleMeta {
        stdout_lossy: true,
        streams_merged_not_interleaved: true,
        ..complete_capture(UTF8_BODY.len())
    };
    let handle = fx.handle(&body, meta);
    assert!(handle.starts_with("evh_"));
    assert_ne!(handle, body.blake3);

    // The last nine bytes start inside 🚀: the slice starts behind it.
    let tail = fx.slice_by_handle(&fx.owner, &handle, (EvidenceAnchor::Tail, 0, Some(9)), None).expect("tail slice");
    assert_eq!(tail.anchor, "tail");
    assert_eq!(tail.slice_start, 23);
    assert_eq!(tail.slice_end, 29);
    assert_eq!(tail.text, "suffix");
    assert!(tail.has_more);
    assert_eq!(tail.next_offset, 6);
    assert!(tail.stdout_lossy);
    assert!(tail.streams_merged_not_interleaved);
}

#[test]
fn a_content_hash_is_not_a_handle() {
    let fx = Fixture::new();
    let body = fx.text(UTF8_BODY);
    fx.handle(&body, complete_capture(UTF8_BODY.len()));
    let error = fx
        .slice_by_handle(&fx.owner, &body.blake3, (EvidenceAnchor::Head, 0, Some(10)), None)
        .expect_err("a hash would let every session read the blob");
    assert!(error.to_string().contains("opaque session handle"), "{error}");
}

#[test]
fn another_session_cannot_tell_whether_a_handle_exists() {
    let fx = Fixture::new();
    let handle = fx.handle(&fx.text(UTF8_BODY), complete_capture(UTF8_BODY.len()));
    let read = |handle: &str| fx.slice_by_handle(&fx.stranger, handle, (EvidenceAnchor::Head, 0, Some(10)), None);
    let foreign = read(&handle).expect_err("handle of another session");
    let missing = read("evh_000000000000000000000000").expect_err("no such handle");
    assert_eq!(foreign.to_string(), missing.to_string());
}

#[test]
fn reads_by_handle_are_clipped_and_counted_against_the_quota() {
    let fx = Fixture::new();
    let small = fx.handle(&fx.text(UTF8_BODY), complete_capture(UTF8_BODY.len()));
    let meta = EvidenceHandleMeta {
        stdout_truncated: true,
        stderr_truncated: true,
        stderr_lossy: true,
        ..complete_capture(FILE_BODY_BYTES)
    };
    let big = fx.handle(&fx.text(&"A".repeat(FILE_BODY_BYTES)), meta);

    let tail = fx.slice_by_handle(&fx.owner, &small, (EvidenceAnchor::Tail, 0, Some(9)), None).expect("small slice");
    assert_eq!(tail.text.len(), 6);
    let clipped =
        fx.slice_by_handle(&fx.owner, &big, (EvidenceAnchor::Head, 0, Some(20_000)), None).expect("clipped slice");
    assert!(clipped.clipped);
    assert_eq!(clipped.slice_end - clipped.slice_start, 8192);
    assert!(clipped.stdout_truncated && clipped.stderr_truncated && clipped.stderr_lossy);
    assert!(clipped.available);
    assert_eq!(fx.metered_bytes(), 6 + 8192);

    let error = fx
        .slice_by_handle(&fx.owner, &big, (EvidenceAnchor::Head, 8192, Some(100)), Some(8192))
        .expect_err("the quota of the handle is used up");
    assert!(error.to_string().contains("QUOTA_EXCEEDED"), "{error}");
}

/// The model gets a message it can act on instead of a failed call.
#[test]
fn a_handle_of_a_changed_or_deleted_blob_file_is_unavailable() {
    let fx = Fixture::new();
    let body = fx.text(&"A".repeat(FILE_BODY_BYTES));
    let handle = fx.handle(&body, complete_capture(FILE_BODY_BYTES));
    let file = fx.blob_file(&body);
    let read = || {
        fx.slice_by_handle(&fx.owner, &handle, (EvidenceAnchor::Head, 0, Some(100)), None).expect("an answer, no error")
    };

    std::fs::write(&file, "B".repeat(FILE_BODY_BYTES)).expect("change the blob file");
    let changed = read();
    assert!(!changed.available);
    assert!(!changed.has_more);
    assert_eq!(changed.error_code.as_deref(), Some("EVIDENCE_UNAVAILABLE"));
    assert!(changed.message.as_deref().unwrap().contains("The evidence is missing"));

    std::fs::remove_file(&file).expect("delete the blob file");
    let deleted = read();
    assert!(!deleted.available);
    assert_eq!(deleted.error_code.as_deref(), Some("EVIDENCE_UNAVAILABLE"));
}

#[test]
fn a_quota_smaller_than_the_next_character_is_used_up() {
    let fx = Fixture::new();
    // Every character is 3 bytes wide.
    let body = fx.text(&"中".repeat(1000));
    let issue = || fx.handle(&body, complete_capture(3000));
    let read =
        |handle: &str, anchor, offset, limit| fx.slice_by_handle(&fx.owner, handle, (anchor, offset, limit), Some(10));

    for anchor in [EvidenceAnchor::Head, EvidenceAnchor::Tail] {
        let handle = issue();
        let first = read(&handle, anchor, 0, None).expect("first slice");
        assert_eq!(first.slice_end - first.slice_start, 9);
        assert_eq!(first.next_offset, 9);
        // One byte of the quota is left.
        let error = read(&handle, anchor, first.next_offset, None).expect_err("the next character needs 3 bytes");
        assert!(error.to_string().contains("QUOTA_EXCEEDED"), "{error}");
        // A tiny limit that the caller chose is still a valid empty page.
        let tiny = read(&issue(), anchor, 0, Some(2)).expect("tiny limit");
        assert!(tiny.text.is_empty());
        assert!(tiny.has_more);
    }

    // The same with the quota of the session and a slice by content hash.
    fx.job_output(&fx.owner, "job-cjk", &[&body]);
    let quota = Some(fx.metered_bytes() + 2);
    let error = fx
        .store
        .read_evidence_slice_metered(fx.owner.as_str(), &body.blake3, 0, None, "classic", quota)
        .expect_err("the next character needs 3 bytes");
    assert!(error.to_string().contains("QUOTA_EXCEEDED"), "{error}");
}

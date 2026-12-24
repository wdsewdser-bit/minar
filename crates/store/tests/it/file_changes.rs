//! Recorded changes of workspace files.

use harness_store::{
    CreateSessionRequest, RecordFileChangeRequest, Store, StoreConfig, StoreError, INLINE_BLOB_THRESHOLD,
};
use harness_types::{BlobRef, ChangeId, EventId, SessionId, Tier, WorkspaceId};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

use crate::support::setup_base;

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
        .update_file_change_preflight_results(vec![(chg_apply.clone(), "passed".to_owned())])
        .expect("update preflight_status");
    assert_eq!(updated, 1);
    assert_eq!(
        store.get_file_change_status(&chg_apply).expect("get"),
        Some(("applied".to_owned(), "passed".to_owned()))
    );

    let bad_status = store.update_file_change_preflight_results(vec![(chg_apply.clone(), "bogus".to_owned())]);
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

fn change(
    id: &str,
    workspace: &WorkspaceId,
    session: &SessionId,
    operation: &str,
    phase: &str,
) -> RecordFileChangeRequest {
    RecordFileChangeRequest {
        change_id: ChangeId::new(format!("fc-{id}")),
        workspace_id: workspace.clone(),
        session_id: session.clone(),
        call_id: None,
        source_checkpoint_id: None,
        path_display: "src/a.rs".to_owned(),
        path_key: "src/a.rs".to_owned(),
        operation: operation.to_owned(),
        before_bytes: None,
        after_bytes: None,
        unified_diff: String::new(),
        phase: phase.to_owned(),
        event_id: EventId::new(format!("ev-fc-{id}")),
        at_ms: 2_000,
    }
}

/// Reverts read the sequence number of the completion: an unfinished change must not have one.
#[test]
fn only_a_finished_change_has_a_completion_number() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);
    let (old, new) = (Some(b"old".to_vec()), Some(b"new".to_vec()));
    let mut expected = Vec::new();
    for (request, finished) in [
        (change("prep", &ws, &sess, "create", "prepared"), false),
        (RecordFileChangeRequest { before_bytes: old, ..change("unc", &ws, &sess, "replace", "uncertain") }, false),
        (
            RecordFileChangeRequest {
                after_bytes: new.clone(),
                unified_diff: "+new".to_owned(),
                ..change("app", &ws, &sess, "create", "applied")
            },
            true,
        ),
        (RecordFileChangeRequest { before_bytes: new, ..change("res", &ws, &sess, "delete", "restored") }, true),
    ] {
        let id = request.change_id.as_str().to_owned();
        let gseq = store.record_file_change(request).expect("valid change") as i64;
        expected.push((id, gseq, finished.then_some(gseq)));
    }
    let rows: Vec<(String, i64, Option<i64>)> = store
        .read_with(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, prepared_gseq, completed_gseq FROM file_change ORDER BY prepared_gseq ASC")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .expect("query changes");
    assert_eq!(rows, expected);
}

#[test]
fn a_change_in_a_workspace_the_session_does_not_belong_to_is_rejected() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, _ws, sess) = setup_base(&store);
    let other = WorkspaceId::new("ws-2");
    store.create_workspace(other.clone(), "D:/Other", "d:/other", 1_000).expect("create the other workspace");
    let error = store
        .record_file_change(RecordFileChangeRequest {
            after_bytes: Some(b"x".to_vec()),
            ..change("cross", &other, &sess, "create", "applied")
        })
        .expect_err("the session belongs to ws-1");
    assert!(matches!(error, StoreError::InvalidArgument(_)));
}

#[test]
fn a_change_whose_operation_phase_and_contents_do_not_fit_is_rejected() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);
    for (index, (operation, phase, before, after)) in [
        ("create", "applied", Some("old"), None),
        ("replace", "applied", None, Some("new")),
        ("delete", "applied", Some("old"), Some("new")),
        ("create", "prepared", Some("old"), None),
        ("replace", "prepared", Some("old"), Some("new")),
        ("rename", "applied", Some("old"), Some("new")),
        ("create", "bogus", None, Some("new")),
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = |text: Option<&str>| text.map(|text| text.as_bytes().to_vec());
        let error = store
            .record_file_change(RecordFileChangeRequest {
                before_bytes: bytes(before),
                after_bytes: bytes(after),
                ..change(&format!("bad-{index}"), &ws, &sess, operation, phase)
            })
            .expect_err("the combination makes no sense");
        assert!(matches!(error, StoreError::InvalidArgument(_)), "case {index}: {error:?}");
    }
}

/// The table itself is the last guard: a change that claims content needs the blob of it.
#[test]
fn the_table_rejects_a_change_with_content_but_without_a_blob() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    setup_base(&store);
    let blob = store.put_blob(b"new", "text/plain").expect("put blob");
    store.shutdown().expect("shutdown");
    let raw = Connection::open(tmp.path().join("database.sqlite")).expect("raw open");
    let insert = |blob: &str| {
        raw.execute(
            &format!(
                "INSERT INTO file_change (
                    id, workspace_id, path_display, path_key, operation,
                    before_exists, after_exists, after_blob_hash, after_blake3,
                    metadata_json, phase, prepared_gseq, completed_gseq
                 ) VALUES ('raw-1', 'ws-1', 'a', 'a', 'create', 0, 1, {blob}, 'deadbeef', '{{}}', 'applied', 1, 1)"
            ),
            [],
        )
    };
    assert!(insert("NULL").is_err(), "after_blob_hash is missing");
    insert(&format!("'{}'", blob.blake3)).expect("the missing blob is the only thing wrong");
}

#[test]
fn a_workspace_path_in_another_case_is_the_same_workspace() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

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
    let variant_key = if cfg!(windows) { r"d:\legacyproj\" } else { "D:/LegacyProj/" };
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
            conn.query_row("SELECT path_key FROM file_change WHERE id = 'fc-norm-key'", [], |r| r.get(0))
                .map_err(StoreError::from)
        })
        .expect("query path_key");
    let expected_key = if cfg!(windows) { "src/sub/file.rs" } else { "Src/Sub/File.rs" };
    assert_eq!(stored_key, expected_key);
}

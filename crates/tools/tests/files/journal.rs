//! What the store keeps of a change, and undoing a batch.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use harness_store::{Store, StoreConfig};
use harness_tools::files::atomic_write_bytes_cas;
use harness_tools::{
    compute_blake3, resolve_workspace_path, BatchOptions, ChangeOperation, ChangePhase, EditHunk, PreflightDiagnostic,
    PreflightStatus, ReadOptions, TierCheckResult, ToolGateway, ToolsError, WriteOptions,
};
use harness_types::{HarnessFeatures, RejectionCode, RevertMode, SessionId, WorkspaceId};

use super::support::{in_batch, journal_of, FakePreflightChecker, TestFixture};

#[test]
fn two_phase_journal_persists_prepared_preflight_event_and_rolls_back_on_store_failure() {
    // Part A + C: prepared phase persisted before disk write; post-write store failure triggers rollback.
    let fx = TestFixture::new();
    fx.seed_file("src/small.rs", b"orig");

    let mut cfg = StoreConfig::new(&fx.store_root);
    cfg.simulated_free_bytes = Some(0);
    let store = Store::open(cfg).expect("open store with simulated full disk");

    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    let (_ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    let big_content = "x".repeat(40_000);
    let err = in_batch(&mut gw, BatchOptions::default(), |g| {
        g.write("src/small.rs", &big_content, WriteOptions { expected_rev: None, force: true })
    })
    .expect_err("post-write put_blob > 32KiB must fail with StorageFull");
    assert!(matches!(err, ToolsError::Store(_)), "expected store error, got {err:?}");
    // A full disk must be named, never reported as a transient failure.
    let text = err.to_string();
    assert!(text.contains("空间不足") && text.contains("1024 MB") && !text.contains("暂时出错"), "{text}");
    // The change was journaled before the write, so the batch can undo it although storing the new bytes failed.
    assert_eq!(fx.read_disk("src/small.rs"), b"orig");

    let events = gw.journal().store().list_events(sess_id.as_str(), 0, 100).expect("list events");
    assert!(
        events.iter().any(|e| e.event_id.as_str().starts_with("ev-fc-prep-")),
        "expected persisted file.change event from prepared phase"
    );

    // Part B: a write that cannot happen (its parent is a file) is a plain error and leaves no trace.
    let fx2 = TestFixture::new();
    fx2.seed_file("src/blocking_file", b"regular file blocking child");
    let mut gw2 = ToolGateway::new(&fx2.workspace_root, fx2.open_store(), HarnessFeatures::default());
    let (_ws2, sess2) = gw2.bootstrap_session().expect("bootstrap session 2");

    let impossible = gw2
        .write("src/blocking_file/child.rs", "cannot write beneath a regular file", WriteOptions::default())
        .expect_err("a file has no children");
    assert!(matches!(impossible, ToolsError::Io(_)), "{impossible:?}");
    assert!(impossible.to_string().contains("src/blocking_file/child.rs was not changed: "), "{impossible}");
    assert!(gw2.journal().entries().is_empty());
    let events2 = gw2.journal().store().list_events(sess2.as_str(), 0, 100).expect("list events 2");
    assert!(!events2.iter().any(|e| e.event_id.as_str().starts_with("ev-fc-uncertain-")));

    // Part D: after the commit of a batch the event stream has a file.preflight event.
    fx2.seed_file("src/ok.rs", b"pub fn a() {}\n");
    gw2.begin_batch(BatchOptions::default()).expect("begin batch");
    gw2.write("src/ok.rs", "pub fn b() {}\n", WriteOptions { force: true, ..WriteOptions::default() })
        .expect("write ok");
    let _rep = gw2.commit_batch().expect("commit batch");
    let events_after = gw2.journal().store().list_events(sess2.as_str(), 0, 100).expect("list events after commit");
    let pf_ev = events_after
        .iter()
        .find(|e| e.event_type == "file.preflight")
        .expect("expected persisted file.preflight event");
    assert_eq!(pf_ev.payload_json["status"], "passed");
}

#[test]
fn explicit_rollback_api_restores_exact_bytes_and_preserves_external_modification() {
    let fx = TestFixture::new();
    let orig_clean = b"pub fn clean() -> i32 { 1 }\n";
    let orig_ext = b"pub fn ext() -> i32 { 2 }\n";
    fx.seed_file("src/clean.rs", orig_clean);
    fx.seed_file("src/ext.rs", orig_ext);

    let checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Passed,
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 2,
                path: Some("src/clean.rs".to_owned()),
                line: Some(1),
                message: "simulated compile error".to_owned(),
            }],
        },
    ));
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);

    gw.begin_batch(BatchOptions::with_two_tier()).expect("begin batch");
    let rc = gw.read("src/clean.rs", ReadOptions::default()).unwrap();
    let re = gw.read("src/ext.rs", ReadOptions::default()).unwrap();

    gw.edit(
        "src/clean.rs",
        vec![EditHunk { start: 1, end: 1, old_anchor: "1".to_owned(), new_text: "100".to_owned() }],
        &rc.rev_short,
    )
    .expect("edit clean");
    gw.edit(
        "src/ext.rs",
        vec![EditHunk { start: 1, end: 1, old_anchor: "{ 2 }".to_owned(), new_text: "{ 200 }".to_owned() }],
        &re.rev_short,
    )
    .expect("edit ext");

    // First commit_batch: preflight fails yet writes stay landed, with snapshots kept for explicit undo.
    let report = gw.commit_batch().expect("commit_batch keeps writes");
    assert_eq!(report.rejection_code, Some(RejectionCode::PreflightFailedNoSquash));
    assert!(!report.squash_allowed);
    assert_eq!(fx.read_disk("src/clean.rs"), b"pub fn clean() -> i32 { 100 }\n");
    assert_eq!(fx.read_disk("src/ext.rs"), b"pub fn ext() -> i32 { 200 }\n");

    // External user edits src/ext.rs before explicit rollback.
    let user_external_bytes = b"pub fn ext() -> i32 { 999 } // user edit\n";
    fx.seed_file("src/ext.rs", user_external_bytes);

    // Explicit rollback API: src/ext.rs hits RESTORE_EXTERNAL_MODIFIED and stays untouched,
    // while clean src/clean.rs is restored byte-for-byte from its BLAKE3 snapshot.
    let rb = gw.rollback_committed_batch(report.batch_id).expect("explicit rollback returns report");
    assert!(!rb.all_restored);
    assert_eq!(rb.restored_paths, vec!["src/clean.rs".to_owned()]);
    assert_eq!(rb.conflicts.len(), 1);
    assert_eq!(rb.conflicts[0].code, RejectionCode::RestoreExternalModified);
    assert_eq!(rb.conflicts[0].path_display, "src/ext.rs");

    assert_eq!(fx.read_disk("src/ext.rs"), user_external_bytes);
    assert_eq!(fx.read_disk("src/clean.rs"), orig_clean);

    let _ = RevertMode::FilesOnly;
}

#[test]
fn rollback_aggregates_multi_edits_per_file_and_survives_external_dir_replacement() {
    let fx = TestFixture::new();
    let v0 = b"pub fn ver() -> i32 { 0 }\n";
    let d0 = b"pub fn doomed() -> i32 { 0 }\n";
    fx.seed_file("src/multi.rs", v0);
    fx.seed_file("src/doomed.rs", d0);

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let b = gw.begin_batch(BatchOptions::default()).expect("begin batch");

    gw.write("src/multi.rs", "pub fn ver() -> i32 { 1 }\n", WriteOptions { force: true, ..WriteOptions::default() })
        .expect("edit 1");
    gw.write("src/multi.rs", "pub fn ver() -> i32 { 2 }\n", WriteOptions { force: true, ..WriteOptions::default() })
        .expect("edit 2");
    gw.write(
        "src/doomed.rs",
        "pub fn doomed() -> i32 { 1 }\n",
        WriteOptions { force: true, ..WriteOptions::default() },
    )
    .expect("edit doomed");

    let rep = gw.commit_batch().expect("commit batch");
    assert_eq!(rep.batch_id, b);

    // External user replaces src/doomed.rs with a directory.
    let doomed_abs = fx.workspace_root.join("src/doomed.rs");
    fs::remove_file(&doomed_abs).expect("remove doomed file");
    fs::create_dir_all(&doomed_abs).expect("replace doomed file with dir");

    let rb = gw.rollback_committed_batch(b).expect("rollback continues past dir replacement conflict");
    assert!(!rb.all_restored);
    assert_eq!(rb.restored_paths, vec!["src/multi.rs".to_owned()]);
    assert_eq!(rb.conflicts.len(), 1);
    assert_eq!(rb.conflicts[0].code, RejectionCode::RestoreExternalModified);
    assert_eq!(rb.conflicts[0].path_display, "src/doomed.rs");
    assert_eq!(fx.read_disk("src/multi.rs"), v0);
    assert!(doomed_abs.is_dir());
}

#[test]
fn force_write_cas_and_stale_abort_cleanup_and_preflight_sqlite_sync() {
    let fx = TestFixture::new();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };

    let checker_pass = Arc::new(FakePreflightChecker::new(TierCheckResult::Passed, TierCheckResult::Passed));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features.clone(), checker_pass);
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    // 1. A change by another program between prepare and write -> STALE_REVISION, and no prepared row stays in the database.
    fx.seed_file("src/abort_me.txt", b"initial");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/abort_me.txt").expect("resolve");
    let mut direct_journal = journal_of(&fx, &ws_id, &sess_id);
    let idx = direct_journal
        .prepare_change(None, &wp, ChangeOperation::Replace, Some(b"initial"), None)
        .expect("prepare change in SQLite");
    assert_eq!(fx.open_store().count_file_changes_in_phase(&ws_id, "prepared").expect("count prepared"), 1);

    let (initial_hash, _) = compute_blake3(b"initial");
    fx.seed_file("src/abort_me.txt", b"external_raced");
    let cas_err = atomic_write_bytes_cas(&wp.abs, Some(&initial_hash), b"stale_write")
        .expect_err("pre-rename CAS must reject concurrent write even for force callers");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    direct_journal.abort_prepared_change(idx);
    assert_eq!(
        fx.open_store().count_file_changes_in_phase(&ws_id, "prepared").expect("count prepared after abort"),
        0,
        "STALE_REVISION abort must leave zero prepared rows in SQLite"
    );

    // 2. A new file (before = None) that somebody else creates just before the rename is refused as well.
    let absent_abs = fx.workspace_root.join("src/race_create.rs");
    fx.seed_file("src/race_create.rs", b"external_created_first");
    let force_race_err = atomic_write_bytes_cas(&absent_abs, None, b"agent_force_write")
        .expect_err("CAS with expected_before=None must reject externally created file");
    assert_eq!(force_race_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/race_create.rs"), b"external_created_first");

    // 3. After a create with force:true and a passed commit_batch, file_change.preflight_status is passed and nothing is
    // left prepared.
    gw.begin_batch(BatchOptions::default()).expect("begin batch 1");
    gw.write("src/force_ok.rs", "pub fn ok_file() -> i32 { 1 }\n", WriteOptions { expected_rev: None, force: true })
        .expect("force write ok_file");
    let report_pass = gw.commit_batch().expect("commit passed batch");
    assert_eq!(report_pass.preflight.as_ref().expect("preflight outcome").status, PreflightStatus::Passed);

    let store_check = fx.open_store();
    assert_eq!(
        store_check.count_file_changes_in_phase(&ws_id, "prepared").expect("zero prepared after pass commit"),
        0
    );
    let passed_cid = &gw.journal().entries().last().expect("applied entry").change_id;
    assert_eq!(
        store_check.get_file_change_status(passed_cid).expect("query file_change status"),
        Some(("applied".to_owned(), "passed".to_owned()))
    );

    // 4. After a real Tier 1 failure file_change.preflight_status is failed; the file stays, the squash is refused.
    let checker_fail = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/force_fail.rs".to_owned()),
                line: Some(1),
                message: "syntax error".to_owned(),
            }],
        },
        TierCheckResult::Passed,
    ));
    let fx2 = TestFixture::new();
    let mut gw_fail = ToolGateway::with_checker(&fx2.workspace_root, fx2.open_store(), features, checker_fail);
    let (ws2, _sess2) = gw_fail.bootstrap_session().expect("bootstrap session 2");
    gw_fail.begin_batch(BatchOptions::default()).expect("begin batch 2");
    gw_fail
        .write("src/force_fail.rs", "pub fn bad_file( {\n", WriteOptions { expected_rev: None, force: true })
        .expect("force write bad_file");
    let report_fail = gw_fail.commit_batch().expect("commit failed batch");
    assert_eq!(report_fail.preflight.as_ref().expect("preflight outcome").status, PreflightStatus::Failed);
    let store_check2 = fx2.open_store();
    assert_eq!(store_check2.count_file_changes_in_phase(&ws2, "prepared").expect("zero prepared after fail commit"), 0);
    let failed_cid = &gw_fail.journal().entries().last().expect("failed batch entry").change_id;
    assert_eq!(
        store_check2.get_file_change_status(failed_cid).expect("query failed file_change status"),
        Some(("applied".to_owned(), "failed".to_owned()))
    );
}

#[test]
fn round3_stale_revision_abort_cleans_prepared_in_memory_and_sqlite() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    fx.seed_file("src/a.rs", b"before_content");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/a.rs").expect("resolve src/a.rs");
    let (before_hash, _) = compute_blake3(b"before_content");

    let mut journal = journal_of(&fx, &ws_id, &sess_id);
    let idx = journal
        .prepare_change(None, &wp, ChangeOperation::Replace, Some(b"before_content"), None)
        .expect("insert prepared row");
    assert_eq!(journal.entries().len(), 1);
    assert_eq!(journal.entries()[idx].phase, ChangePhase::Prepared);
    assert_eq!(fx.open_store().count_file_changes_in_phase(&ws_id, "prepared").expect("count prepared before cas"), 1);

    // The write of somebody else makes the check before the rename fail: the change is given up and its prepared row goes.
    fx.seed_file("src/a.rs", b"concurrent_external_change");
    let err = atomic_write_bytes_cas(&wp.abs, Some(&before_hash), b"agent_after")
        .expect_err("CAS mismatch yields StaleRevision");
    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    journal.abort_prepared_change(idx);

    assert!(journal.entries().is_empty(), "aborted prepared entry must be removed from in-memory journal");
    assert_eq!(
        fx.open_store().count_file_changes_in_phase(&ws_id, "prepared").expect("count prepared after abort"),
        0,
        "aborted prepared row must not remain in SQLite file_change"
    );
    assert_eq!(fx.read_disk("src/a.rs"), b"concurrent_external_change");
}

#[test]
fn round4_stale_abort_emits_paired_abort_event_preserving_seq_continuity() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    fx.seed_file("src/abort_event.rs", b"before_v1");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/abort_event.rs").expect("resolve");
    let (before_hash, _) = compute_blake3(b"before_v1");

    // 1. A prepared change writes a file.change event with phase=prepared.
    let mut journal = journal_of(&fx, &ws_id, &sess_id);
    let idx =
        journal.prepare_change(None, &wp, ChangeOperation::Replace, Some(b"before_v1"), None).expect("prepare change");
    let aborted_cid = journal.entries()[idx].change_id.clone();

    // 2. Somebody else changes the file, the check before the rename returns STALE_REVISION, abort_prepared_change follows.
    fx.seed_file("src/abort_event.rs", b"concurrent_external_v2");
    let cas_err =
        atomic_write_bytes_cas(&wp.abs, Some(&before_hash), b"agent_stale_write").expect_err("CAS mismatch must fail");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    journal.abort_prepared_change(idx);

    assert!(journal.entries().is_empty());
    let store = fx.open_store();
    assert_eq!(store.count_file_changes_in_phase(&ws_id, "prepared").expect("zero prepared rows"), 0);
    assert_eq!(store.get_file_change_status(&aborted_cid).expect("status"), None);

    // 3. The events are numbered without a gap, and the prepared one has its file.change.aborted.
    let events_mid = store.list_events(sess_id.as_str(), 0, 100).expect("list events");
    for (idx_ev, ev) in events_mid.iter().enumerate() {
        assert_eq!(ev.seq, (idx_ev as u64) + 1, "event stream seq must remain contiguous without gaps");
    }
    let prep_ev = events_mid
        .iter()
        .find(|ev| {
            ev.event_type == "file.change"
                && ev.payload_json["change_id"] == aborted_cid.as_str()
                && ev.payload_json["phase"] == "prepared"
        })
        .expect("prepared file.change event exists per SPEC 1.4");
    let abort_ev = events_mid
        .iter()
        .find(|ev| ev.event_type == "file.change.aborted" && ev.payload_json["change_id"] == aborted_cid.as_str())
        .expect("STALE abort must emit paired file.change.aborted termination event");
    assert_eq!(abort_ev.payload_json["prepared_gseq"], prep_ev.gseq);
    assert_eq!(abort_ev.payload_json["aborted"], true);
    assert!(abort_ev.seq > prep_ev.seq);

    // No other state of this change stays open.
    let all_prepared_ids: Vec<&str> = events_mid
        .iter()
        .filter(|e| e.event_type == "file.change" && e.payload_json["phase"] == "prepared")
        .filter_map(|e| e.payload_json["change_id"].as_str())
        .collect();
    for cid in all_prepared_ids {
        let closed = events_mid.iter().any(|e| {
            e.payload_json["change_id"] == cid
                && ((e.event_type == "file.change"
                    && matches!(e.payload_json["phase"].as_str(), Some("applied" | "uncertain" | "restored")))
                    || e.event_type == "file.change.aborted")
        });
        assert!(closed, "prepared file.change {cid} must not remain orphaned in event stream");
    }

    // 4. A later write of the same session continues the numbers and is applied.
    gw.begin_batch(BatchOptions::default()).expect("begin follow-up batch");
    let fresh = gw.read("src/abort_event.rs", ReadOptions::default()).expect("re-read disk");
    gw.write(
        "src/abort_event.rs",
        "valid_followup\n",
        WriteOptions { expected_rev: Some(fresh.rev_short), force: false },
    )
    .expect("followup write succeeds");
    gw.commit_batch().expect("commit followup");

    let events_final = store.list_events(sess_id.as_str(), 0, 100).expect("list final events");
    for (idx_ev, ev) in events_final.iter().enumerate() {
        assert_eq!(ev.seq, (idx_ev as u64) + 1, "event stream seq after followup write must stay contiguous");
    }
}

#[test]
fn round3_set_preflight_status_updates_sqlite_file_change_column() {
    fn verify_status(tier1: TierCheckResult, expected_col: &str) {
        let fx = TestFixture::new();
        let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
        let checker = Arc::new(FakePreflightChecker::new(tier1, TierCheckResult::Passed));
        let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
        let (ws_id, _sess_id) = gw.bootstrap_session().expect("bootstrap session");

        gw.begin_batch(BatchOptions::default()).expect("begin batch");
        gw.write("src/status_sync.rs", "pub fn s() -> i32 { 42 }\n", WriteOptions::default()).expect("write file");

        let cid_before = gw.journal().entries().last().expect("entry before commit").change_id.clone();
        assert_eq!(
            fx.open_store().get_file_change_status(&cid_before).expect("status before commit"),
            Some(("applied".to_owned(), "not_run".to_owned()))
        );

        let _report = gw.commit_batch().expect("commit batch");
        let store = fx.open_store();
        assert_eq!(store.count_file_changes_in_phase(&ws_id, "prepared").expect("zero prepared"), 0);
        assert_eq!(
            store.get_file_change_status(&cid_before).expect("status after commit"),
            Some(("applied".to_owned(), expected_col.to_owned()))
        );
    }

    verify_status(TierCheckResult::Passed, "passed");
    verify_status(TierCheckResult::TimedOut, "skipped");
    verify_status(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/status_sync.rs".to_owned()),
                line: Some(1),
                message: "synthetic syntax failure".to_owned(),
            }],
        },
        "failed",
    );
}

// Two fresh processes reuse one store; reset counters must not collide with durable event IDs.
#[test]
fn r2_write_child_process() {
    let Ok(root) = std::env::var("HARNESS_R2_CHILD_ROOT") else {
        return;
    };
    let store = Store::open(StoreConfig::new(Path::new(&root).join("store"))).unwrap();
    let mut gateway = ToolGateway::new(Path::new(&root).join("workspace"), store, HarnessFeatures::vanilla_classic());
    gateway.attach_session(
        WorkspaceId::new(std::env::var("HARNESS_R2_WS").unwrap()),
        SessionId::new(std::env::var("HARNESS_R2_SID").unwrap()),
    );
    let revision = fs::read(Path::new(&root).join("workspace/restart.txt")).ok().map(|bytes| compute_blake3(&bytes).0);
    gateway
        .write(
            "restart.txt",
            &std::env::var("HARNESS_R2_CONTENT").unwrap(),
            WriteOptions { expected_rev: revision, force: false },
        )
        .unwrap();
}

#[test]
fn r2_writes_survive_service_process_restart_without_event_id_conflict() {
    let f = TestFixture::new();
    let store = f.open_store();
    let mut gateway = ToolGateway::new(f.workspace_root.clone(), store, HarnessFeatures::vanilla_classic());
    let (ws, sid) = gateway.bootstrap_session().unwrap();
    drop(gateway);
    for content in ["first", "second"] {
        let result = harness_process::command(std::env::current_exe().unwrap())
            .args(["--exact", "journal::r2_write_child_process", "--nocapture"])
            .env("HARNESS_R2_CHILD_ROOT", f._tmp.path())
            .env("HARNESS_R2_WS", ws.as_str())
            .env("HARNESS_R2_SID", sid.as_str())
            .env("HARNESS_R2_CONTENT", content)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }
    assert_eq!(f.read_disk("restart.txt"), b"second");
    let store = f.open_store();
    let rows: i64 =
        store.read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM file_change", [], |r| r.get(0))?)).unwrap();
    assert_eq!(rows, 2);
}

// Keep a test-side ledger even after SQL rows are truncated; MAX(live IDs) is not enough.
#[test]
fn r2_uuidv7_reopen_rollback_and_truncation_never_reuse_historical_ids() {
    use std::collections::BTreeSet;
    fn newly_persisted(store: &Store, after: i64) -> (i64, Vec<String>) {
        store.read_with(|c| {
            let high = c.query_row("SELECT COALESCE(MAX(gseq),0) FROM event", [], |r| r.get(0))?;
            let mut q = c.prepare("SELECT event_id FROM event WHERE gseq>?1 UNION ALL SELECT id FROM file_change WHERE prepared_gseq>?1")?;
            let rows = q.query_map([after], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok((high, rows))
        }).unwrap()
    }
    let f = TestFixture::new();
    let store = f.open_store();
    let mut gateway = ToolGateway::new(f.workspace_root.clone(), store.clone(), HarnessFeatures::vanilla_classic());
    let (ws, sid) = gateway.bootstrap_session().unwrap();
    let (mut high, initial) = newly_persisted(&store, 0);
    let mut history: BTreeSet<_> = initial.into_iter().collect();
    drop(gateway);
    store.shutdown().unwrap();
    drop(store);
    for round in 0..4 {
        // A fresh process opens and closes the very same database on every allocation.
        let output = harness_process::command(std::env::current_exe().unwrap())
            .args(["--exact", "journal::r2_write_child_process", "--nocapture"])
            .env("HARNESS_R2_CHILD_ROOT", f._tmp.path())
            .env("HARNESS_R2_WS", ws.as_str())
            .env("HARNESS_R2_SID", sid.as_str())
            .env("HARNESS_R2_CONTENT", format!("round {round}"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let store = f.open_store();
        let (next, ids) = newly_persisted(&store, high);
        assert_eq!(ids.len(), 3, "prepared event + applied event + change ID");
        for id in ids {
            assert!(history.insert(id), "new ID must never have appeared in any historical round");
        }
        high = next;
        if round == 1 {
            let mut gateway =
                ToolGateway::new(f.workspace_root.clone(), store.clone(), HarnessFeatures::vanilla_classic());
            gateway.attach_session(ws.clone(), sid.clone());
            gateway.begin_batch(BatchOptions::default()).unwrap();
            gateway.write("rolled-back.txt", "abandoned", WriteOptions::default()).unwrap();
            assert!(gateway.rollback_batch().unwrap().all_restored);
            assert!(!f.workspace_root.join("rolled-back.txt").exists());
            let (next, ids) = newly_persisted(&store, high);
            assert!(ids.len() >= 4, "rollback allocates its own persistent audit ID");
            for id in ids {
                assert!(history.insert(id), "rollback must not reuse a historical ID");
            }
            high = next;
            drop(gateway);
            // Deliberately remove live file audit rows as a harsher event-truncation case;
            // the in-memory test ledger retains every removed ID, like jobs/provider history.
            store.write_with(|tx, _| {
                tx.execute("DELETE FROM file_change", [])?;
                tx.execute("DELETE FROM event_blob WHERE event_id IN (SELECT event_id FROM event WHERE type='file.change')", [])?;
                tx.execute("DELETE FROM event WHERE type='file.change'", [])?;
                Ok(())
            }).unwrap();
        }
        store.shutdown().unwrap();
    }
    assert!(history.len() >= 17);
}

#[test]
fn r2_tool_storage_errors_explain_next_step_without_raw_database_details() {
    let error =
        ToolsError::Store(harness_store::StoreError::Io(std::io::Error::other("UNIQUE constraint failed: event.id")));
    let shown = error.to_string();
    assert!(!shown.contains("UNIQUE"));
    assert!(!shown.contains("event.id"));
    assert!(shown.contains("重试"));
    assert!(format!("{error:?}").contains("UNIQUE"));
}

#[test]
fn keeper_run_code_restores_beside_live_batch_and_shares_write_lease() {
    let fx = TestFixture::new();
    let mut front = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let foreground = front.begin_batch(BatchOptions::default()).unwrap();
    front.write("front.txt", "foreground", WriteOptions::default()).unwrap();
    let mut keeper = front.fork_for_keeper(front.features().clone());
    let restored = foreground + 1;
    keeper
        .restore_hot_empty_batch(
            restored,
            (harness_types::JobId::new("keeper-job"), harness_types::RunId::new("keeper-run")),
        )
        .unwrap();
    assert_eq!(keeper.hot_empty_batch(), Some(restored));
    let lock = front.write_lock();
    let lease = lock.lock().unwrap();
    let err = keeper.write("keeper.txt", "background", WriteOptions::default()).unwrap_err();
    assert_eq!(err.rejection_code(), Some(RejectionCode::WorkspaceLocked));
    drop(lease);
    keeper.write("keeper.txt", "background", WriteOptions::default()).unwrap();
    let report = keeper.commit_batch().unwrap();
    assert_eq!(report.batch_id, restored);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].path, "keeper.txt");
    let report = front.commit_batch().unwrap();
    assert_eq!(report.batch_id, foreground);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].path, "front.txt");
}

#[test]
fn hot_run_code_handoff_requires_an_empty_non_squash_batch() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut old = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::default());
    let empty = old.begin_batch(BatchOptions { squash_transaction: false, ..BatchOptions::with_two_tier() }).unwrap();
    assert_eq!(old.hot_empty_batch(), Some(empty));
    old.write("src/new.rs", "fn example() {}\n", WriteOptions::default()).unwrap();
    assert_eq!(old.hot_empty_batch(), None, "even a completed write is pending batch settlement");
    old.rollback_batch().unwrap();
    old.begin_batch(BatchOptions { squash_transaction: true, ..BatchOptions::default() }).unwrap();
    assert_eq!(old.hot_empty_batch(), None, "explicit squash is never reattached");
    old.rollback_batch().unwrap();

    let mut next = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    next.restore_hot_empty_batch(
        empty,
        (harness_types::JobId::new("original-job"), harness_types::RunId::new("original-run")),
    )
    .unwrap();
    assert_eq!(next.hot_empty_batch(), Some(empty));
    let report = next.commit_batch().unwrap();
    assert_eq!(report.batch_id, empty);
    assert!(!report.squash_allowed);
}

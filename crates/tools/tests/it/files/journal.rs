//! What the store keeps of a change, and undoing a batch.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use harness_store::{Store, StoreConfig};
use harness_tools::files::atomic_write_bytes_cas;
use harness_tools::{
    compute_blake3, resolve_workspace_path, BatchOptions, ChangeOperation, ChangePhase, PreflightDiagnostic,
    ReadOptions, TierCheckResult, ToolGateway, ToolsError, WriteOptions,
};
use harness_types::{HarnessFeatures, RejectionCode, SessionId, WorkspaceId};

use super::support::{forced, in_batch, journal_of, FakePreflightChecker, TestFixture};
use serde_json::json;

#[test]
fn a_batch_whose_store_is_full_is_undone_and_the_error_names_the_full_disk() {
    let fx = TestFixture::new();
    fx.seed_file("src/small.rs", b"orig");
    let mut config = StoreConfig::new(&fx.store_root);
    config.simulated_free_bytes = Some(0);
    let store = Store::open(config).unwrap();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    let (_, session) = gw.bootstrap_session().unwrap();

    // More than 32 KiB go into a file of their own, and for that the disk is too full.
    let long = "x".repeat(40_000);
    let error = in_batch(&mut gw, BatchOptions::default(), |gw| gw.write("src/small.rs", &long, forced())).unwrap_err();
    assert!(matches!(error, ToolsError::Store(_)), "{error:?}");
    // A full disk must be named, never reported as a transient failure.
    let text = error.to_string();
    assert!(
        text.contains("low on space") && text.contains("1024 MB") && !text.contains("failed for a moment"),
        "{text}"
    );
    // The change was journaled before the write, so the batch can undo it although storing the new bytes failed.
    assert_eq!(fx.read_disk("src/small.rs"), b"orig");
    let events = gw.journal().store().list_events(session.as_str(), 0, 100).unwrap();
    assert!(events.iter().any(|event| event.event_id.as_str().starts_with("ev-fc-prep-")));
    // A write of its own is undone in the same way.
    let error = gw.write("src/small.rs", &long, forced()).unwrap_err();
    assert!(matches!(error, ToolsError::Store(_)), "{error:?}");
    assert_eq!(fx.read_disk("src/small.rs"), b"orig");
}

#[test]
fn a_write_that_cannot_happen_is_a_plain_error_and_leaves_no_trace() {
    let fx = TestFixture::new();
    fx.seed_file("src/file", b"a file has no children");
    let mut gw = fx.gateway();
    let (_, session) = gw.bootstrap_session().unwrap();
    let error = gw.write("src/file/child.rs", "x", WriteOptions::default()).unwrap_err();
    assert!(matches!(error, ToolsError::Io(_)), "{error:?}");
    assert!(error.to_string().contains("src/file/child.rs was not changed: "), "{error}");
    assert!(gw.journal().entries().is_empty());
    let events = gw.journal().store().list_events(session.as_str(), 0, 100).unwrap();
    assert!(!events.iter().any(|event| event.event_id.as_str().starts_with("ev-fc-uncertain-")));
}

#[test]
fn the_end_of_a_batch_leaves_an_event_with_the_result_of_its_check() {
    let fx = TestFixture::new();
    let mut gw = fx.gateway();
    let (_, session) = gw.bootstrap_session().unwrap();
    in_batch(&mut gw, BatchOptions::default(), |gw| gw.write("src/ok.rs", "pub fn ok() {}\n", WriteOptions::default()))
        .unwrap();
    let events = gw.journal().store().list_events(session.as_str(), 0, 100).unwrap();
    let check = events.iter().find(|event| event.event_type == "file.preflight").expect("an event of the check");
    assert_eq!(check.payload_json["status"], "passed");
}

#[test]
fn undoing_a_batch_restores_its_files_except_those_that_somebody_else_has_changed_since() {
    let fx = TestFixture::new();
    let text = |version: u32| format!("pub fn version() -> u32 {{ {version} }}\n");
    for path in ["src/ours.rs", "src/edited.rs", "src/replaced.rs"] {
        fx.seed_file(path, text(0).as_bytes());
    }
    let mut gw = fx.gateway();
    let batch = gw.begin_batch(BatchOptions::default()).unwrap();
    // The undo goes back to before the first of several writes.
    for (path, version) in [("src/ours.rs", 1), ("src/ours.rs", 2), ("src/edited.rs", 1), ("src/replaced.rs", 1)] {
        gw.write(path, &text(version), forced()).unwrap();
    }
    assert_eq!(gw.commit_batch().unwrap().batch_id, batch);

    fx.seed_file("src/edited.rs", b"of the user\n");
    let replaced = fx.workspace_root.join("src/replaced.rs");
    fs::remove_file(&replaced).unwrap();
    fs::create_dir(&replaced).unwrap();

    let report = gw.rollback_committed_batch(batch).unwrap();
    assert!(!report.all_restored);
    assert_eq!(report.restored_paths, ["src/ours.rs"]);
    let mut conflicts: Vec<_> =
        report.conflicts.iter().map(|found| (found.path_display.as_str(), found.code)).collect();
    conflicts.sort_by_key(|found| found.0);
    let external = RejectionCode::RestoreExternalModified;
    assert_eq!(conflicts, [("src/edited.rs", external), ("src/replaced.rs", external)]);
    assert_eq!(fx.read_disk("src/ours.rs"), text(0).as_bytes());
    assert_eq!(fx.read_disk("src/edited.rs"), b"of the user\n");
    assert!(replaced.is_dir());
    let phases: Vec<_> = gw.journal().entries().iter().map(|entry| entry.phase).collect();
    assert_eq!(phases, [ChangePhase::Restored, ChangePhase::Restored, ChangePhase::Applied, ChangePhase::Applied]);
}

#[test]
fn undoing_a_batch_brings_back_a_deleted_file_also_if_a_later_write_failed() {
    let fx = TestFixture::new();
    fx.seed_file("src/old.txt", b"text\r\n");
    let mut gw = fx.gateway();
    gw.begin_batch(BatchOptions::default()).unwrap();
    let second = gw.begin_batch(BatchOptions::default()).unwrap_err();
    assert!(second.to_string().contains("a batch is already active"), "{second}");
    gw.apply_patch("*** Begin Patch\n*** Delete File: src/old.txt\n*** End Patch").unwrap();
    gw.write("src/new.txt", "x", WriteOptions::default()).unwrap();
    gw.write("src/new.txt/below.txt", "x", WriteOptions::default()).unwrap_err();
    assert!(gw.rollback_batch().unwrap().all_restored);
    assert_eq!(fx.read_disk("src/old.txt"), b"text\r\n");
    assert!(!fx.workspace_root.join("src/new.txt").exists());
}

#[test]
fn a_change_given_up_before_its_write_is_closed_in_the_store_and_in_the_events() {
    let fx = TestFixture::new();
    let mut gw = fx.gateway();
    let (workspace, session) = gw.bootstrap_session().unwrap();
    let path = "src/raced.rs";
    fx.seed_file(path, b"before");
    let target = resolve_workspace_path(&fx.workspace_root, path).unwrap();
    let store = fx.open_store();
    let open_changes = || store.count_file_changes_in_phase(&workspace, "prepared").unwrap();
    // Every event, numbered without a gap.
    let events = || {
        let events = store.list_events(session.as_str(), 0, 100).unwrap();
        assert!(events.iter().zip(1..).all(|(event, number)| event.seq == number), "{events:?}");
        events
    };

    let mut journal = journal_of(&fx, &workspace, &session);
    let index = journal.prepare_change(None, &target, ChangeOperation::Replace, Some(b"before"), None).unwrap();
    assert_eq!(journal.entries()[index].phase, ChangePhase::Prepared);
    let change = journal.entries()[index].change_id.clone();
    assert_eq!(open_changes(), 1);

    fx.seed_file(path, b"of somebody else");
    let before = compute_blake3(b"before").0;
    let error = atomic_write_bytes_cas(&target.abs, Some(&before), b"of the agent").unwrap_err();
    assert_eq!(error.rejection_code(), Some(RejectionCode::StaleRevision));
    journal.abort_prepared_change(index);
    assert_eq!(fx.read_disk(path), b"of somebody else");
    assert!(journal.entries().is_empty());
    assert_eq!(open_changes(), 0);
    assert_eq!(store.get_file_change_status(&change).unwrap(), None);

    let seen = events();
    let of_change: Vec<_> = seen.iter().filter(|event| event.payload_json["change_id"] == change.as_str()).collect();
    let [prepared, aborted] = of_change[..] else { panic!("{of_change:?}") };
    assert_eq!((prepared.event_type.as_str(), &prepared.payload_json["phase"]), ("file.change", &json!("prepared")));
    assert_eq!(aborted.event_type, "file.change.aborted");
    assert_eq!(aborted.payload_json["prepared_gseq"], prepared.gseq);
    assert_eq!(aborted.payload_json["aborted"], true);

    in_batch(&mut gw, BatchOptions::default(), |gw| {
        let expected_rev = Some(gw.read(path, ReadOptions::default())?.rev_short);
        gw.write(path, "later\n", WriteOptions { expected_rev, force: false })
    })
    .unwrap();
    assert!(events().len() > seen.len());
}

#[test]
fn the_result_of_the_check_is_kept_with_each_change() {
    let broken = PreflightDiagnostic {
        tier: 1,
        path: Some("src/new.rs".to_owned()),
        line: Some(1),
        message: "broken".to_owned(),
    };
    for (answer, status) in [
        (TierCheckResult::Passed, "passed"),
        (TierCheckResult::TimedOut, "skipped"),
        (TierCheckResult::Failed { diagnostics: vec![broken] }, "failed"),
    ] {
        let fx = TestFixture::new();
        let mut gw = fx.gateway_checked_by(Arc::new(FakePreflightChecker::new(answer, TierCheckResult::Passed)));
        let (workspace, _) = gw.bootstrap_session().unwrap();
        gw.begin_batch(BatchOptions::default()).unwrap();
        gw.write("src/new.rs", "pub fn new() {}\n", WriteOptions::default()).unwrap();
        let change = gw.journal().entries()[0].change_id.clone();
        let store = fx.open_store();
        let kept = || store.get_file_change_status(&change).unwrap().unwrap();
        assert_eq!(kept(), ("applied".to_owned(), "not_run".to_owned()));

        let report = gw.commit_batch().unwrap();
        assert_eq!(report.preflight.unwrap().status.as_str(), status);
        assert_eq!(kept(), ("applied".to_owned(), status.to_owned()));
        assert_eq!(store.count_file_changes_in_phase(&workspace, "prepared").unwrap(), 0);
    }
}

/// The child process of the test below: one write to the store and the workspace it is given.
#[test]
fn one_write_in_a_process_of_its_own() {
    let Ok(root) = std::env::var("HARNESS_TEST_CHILD_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let given = |name: &str| std::env::var(name).unwrap();
    let store = Store::open(StoreConfig::new(root.join("store"))).unwrap();
    let mut gateway = ToolGateway::new(root.join("workspace"), store, HarnessFeatures::vanilla_classic());
    gateway.attach_session(
        WorkspaceId::new(given("HARNESS_TEST_CHILD_WORKSPACE")),
        SessionId::new(given("HARNESS_TEST_CHILD_SESSION")),
    );
    let expected_rev = fs::read(root.join("workspace/restart.txt")).ok().map(|bytes| compute_blake3(&bytes).0);
    let options = WriteOptions { expected_rev, force: false };
    gateway.write("restart.txt", &given("HARNESS_TEST_CHILD_TEXT"), options).unwrap();
}

// Keep a test-side ledger even after SQL rows are truncated; MAX(live IDs) is not enough.
#[test]
fn no_id_is_used_a_second_time_after_a_restart_an_undo_or_deleted_rows() {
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
            .args(["--exact", "files::journal::one_write_in_a_process_of_its_own", "--nocapture"])
            .env("HARNESS_TEST_CHILD_ROOT", f._tmp.path())
            .env("HARNESS_TEST_CHILD_WORKSPACE", ws.as_str())
            .env("HARNESS_TEST_CHILD_SESSION", sid.as_str())
            .env("HARNESS_TEST_CHILD_TEXT", format!("round {round}"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(f.read_disk("restart.txt"), format!("round {round}").as_bytes());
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
fn a_storage_error_tells_the_next_step_and_no_details_of_the_database() {
    let error =
        ToolsError::Store(harness_store::StoreError::Io(std::io::Error::other("UNIQUE constraint failed: event.id")));
    let shown = error.to_string();
    assert!(!shown.contains("UNIQUE"));
    assert!(!shown.contains("event.id"));
    assert!(shown.contains("try again"));
    assert!(format!("{error:?}").contains("UNIQUE"));
}

#[test]
fn keeper_run_code_restores_beside_live_batch_and_shares_write_lease() {
    let fx = TestFixture::new();
    let mut front = fx.gateway();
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
    fx.seed_file("src/file", b"a file has no children");
    let store = fx.open_store();
    let mut old = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::default());
    let empty = old.begin_batch(BatchOptions { squash_transaction: false, ..BatchOptions::with_two_tier() }).unwrap();
    old.write("src/file/child.rs", "x", WriteOptions::default()).unwrap_err();
    assert_eq!(old.hot_empty_batch(), Some(empty), "a write that failed leaves nothing to settle");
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

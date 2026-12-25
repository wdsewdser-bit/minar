//! The check at the end of a batch: when it runs, what it reports and what follows from it.

use std::fs;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use harness_tools::{
    compute_blake3, BatchOptions, ChangeOperation, EditHunk, PreflightDiagnostic, PreflightStatus, ReadOptions,
    SyntaxCheck, SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner, TierCheckResult, ToolGateway,
    TouchedFile, WriteOptions,
};
use harness_types::{HarnessFeatures, RejectionCode};

use super::support::{in_batch, syntax_gate, FakePreflightChecker, TestFixture};

#[test]
fn cross_file_batch_preflight_runs_once_at_commit_and_respects_feature_toggle() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn a() -> i32 { 1 }\n");
    fx.seed_file("src/b.rs", b"pub fn b() -> i32 { 2 }\n");

    let checker = Arc::new(FakePreflightChecker::new(TierCheckResult::Passed, TierCheckResult::Passed));
    let store = fx.open_store();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, store, features, checker.clone());

    let report = in_batch(&mut gw, BatchOptions::with_two_tier(), |batch| {
        let ra = batch.read("src/a.rs", ReadOptions::default())?;
        let rb = batch.read("src/b.rs", ReadOptions::default())?;
        batch.edit(
            "src/a.rs",
            vec![EditHunk { start: 1, end: 1, old_anchor: "1".to_owned(), new_text: "10".to_owned() }],
            &ra.rev_short,
        )?;
        // Preflight must NOT run mid-batch.
        assert_eq!(checker.tier1_count(), 0);
        assert_eq!(checker.tier2_count(), 0);

        batch.edit(
            "src/b.rs",
            vec![EditHunk { start: 1, end: 1, old_anchor: "{ 2 }".to_owned(), new_text: "{ 20 }".to_owned() }],
            &rb.rev_short,
        )?;
        batch.write("src/c.rs", "pub fn c() -> i32 { 30 }\n", WriteOptions::default())?;
        Ok(())
    })
    .expect("cross-file batch preflight passes");

    assert_eq!(checker.tier1_count(), 1);
    assert_eq!(checker.tier2_count(), 1);
    assert_eq!(checker.batches(), vec![vec!["src/a.rs".to_owned(), "src/b.rs".to_owned(), "src/c.rs".to_owned()]]);
    let pf = report.preflight.expect("preflight outcome present");
    assert_eq!(pf.status, PreflightStatus::Passed);
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);
    assert!(report.diagnostics.is_empty());

    // Verify disabling enable_silent_preflight (vanilla_classic) skips preflight completely.
    let failing_checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/a.rs".to_owned()),
                line: Some(1),
                message: "should not run".to_owned(),
            }],
        },
        TierCheckResult::Passed,
    ));
    let mut gw_off = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::vanilla_classic(),
        failing_checker.clone(),
    );
    let off_report = in_batch(&mut gw_off, BatchOptions::with_two_tier(), |batch| {
        let ra = batch.read("src/a.rs", ReadOptions::default())?;
        batch.edit(
            "src/a.rs",
            vec![EditHunk { start: 1, end: 1, old_anchor: "10".to_owned(), new_text: "11".to_owned() }],
            &ra.rev_short,
        )?;
        Ok(())
    })
    .expect("vanilla_classic skips preflight");
    assert_eq!(failing_checker.tier1_count(), 0);
    assert!(off_report.preflight.is_none());
    assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 { 11 }\n");
}

#[test]
fn batch_preflight_failure_keeps_writes_disallows_squash_and_reports_diagnostics() {
    let fx = TestFixture::new();
    let orig_a = b"pub fn a() -> i32 {\n    1\n}\n";
    let orig_b = b"pub fn b() -> i32 {\n    2\n}\n";

    // Case A: Built-in Tier 1 detects unclosed brace -> writes stay on disk per SPEC 1.8/4.4,
    // returns PREFLIGHT_FAILED_NO_SQUASH + squash_allowed=false + diagnostics.
    {
        fx.seed_file("src/a.rs", orig_a);
        fx.seed_file("src/b.rs", orig_b);
        let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
        let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), features);
        let report = in_batch(&mut gw, BatchOptions::default(), |batch| {
            let ra = batch.read("src/a.rs", ReadOptions::default())?;
            let rb = batch.read("src/b.rs", ReadOptions::default())?;
            batch.edit(
                "src/a.rs",
                vec![EditHunk { start: 2, end: 2, old_anchor: "    1".to_owned(), new_text: "    100".to_owned() }],
                &ra.rev_short,
            )?;
            // Introduce unclosed '{' in src/b.rs.
            batch.edit(
                "src/b.rs",
                vec![EditHunk {
                    start: 1,
                    end: 3,
                    old_anchor: "pub fn b() -> i32 {\n    2\n}".to_owned(),
                    new_text: "pub fn b() -> i32 {\n    200".to_owned(),
                }],
                &rb.rev_short,
            )?;
            batch.write("src/created_tmp.rs", "pub fn tmp() {}\n", WriteOptions::default())?;
            Ok(())
        })
        .expect("SPEC 1.8/4.4: preflight failure keeps writes landed and returns NO_SQUASH report");

        assert_eq!(report.rejection_code, Some(RejectionCode::PreflightFailedNoSquash));
        assert!(!report.squash_allowed);
        let pf = report.preflight.expect("preflight outcome");
        assert_eq!(pf.status, PreflightStatus::Failed);
        assert!(!pf.allow_squash);
        assert!(!report.diagnostics.is_empty());
        assert_eq!(report.diagnostics[0].path.as_deref(), Some("src/b.rs"));

        // Disk must retain post-write content.
        assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 {\n    100\n}\n");
        assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 {\n    200\n");
        assert_eq!(fx.read_disk("src/created_tmp.rs"), b"pub fn tmp() {}\n");
    }

    // Case B: Injectable fake Tier 2 compiler failure -> keeps writes + squash_allowed=false + diagnostics,
    // while pre-write snapshots remain in journal for future explicit rollback_committed_batch.
    {
        fx.seed_file("src/a.rs", orig_a);
        fx.seed_file("src/b.rs", orig_b);
        let _ = fs::remove_file(fx.workspace_root.join("src/created_tmp.rs"));

        let checker = Arc::new(FakePreflightChecker::new(
            TierCheckResult::Passed,
            TierCheckResult::Failed {
                diagnostics: vec![PreflightDiagnostic {
                    tier: 2,
                    path: Some("src/b.rs".to_owned()),
                    line: Some(2),
                    message: "mismatched types: expected i32, found &str".to_owned(),
                }],
            },
        ));
        let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
        let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
        let report = in_batch(&mut gw, BatchOptions::with_two_tier(), |batch| {
            let ra1 = batch.read("src/a.rs", ReadOptions::default())?;
            let e1 = batch.edit(
                "src/a.rs",
                vec![EditHunk { start: 2, end: 2, old_anchor: "    1".to_owned(), new_text: "    10".to_owned() }],
                &ra1.rev_short,
            )?;
            // Second edit to src/a.rs within same batch.
            batch.edit(
                "src/a.rs",
                vec![EditHunk { start: 2, end: 2, old_anchor: "    10".to_owned(), new_text: "    20".to_owned() }],
                &e1.after_rev_short,
            )?;
            let rb = batch.read("src/b.rs", ReadOptions::default())?;
            batch.edit(
                "src/b.rs",
                vec![EditHunk { start: 2, end: 2, old_anchor: "    2".to_owned(), new_text: "    \"bad\"".to_owned() }],
                &rb.rev_short,
            )?;
            batch.write("src/new_file.rs", "pub fn x() {}\n", WriteOptions::default())?;
            Ok(())
        })
        .expect("tier 2 failure keeps writes and marks NO_SQUASH");

        assert_eq!(report.rejection_code, Some(RejectionCode::PreflightFailedNoSquash));
        assert!(!report.squash_allowed);
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].tier, 2);
        assert_eq!(report.diagnostics[0].line, Some(2));
        assert!(report.diagnostics[0].message.contains("mismatched types"));

        // Writes remain landed on disk.
        assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 {\n    20\n}\n");
        assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 {\n    \"bad\"\n}\n");
        assert_eq!(fx.read_disk("src/new_file.rs"), b"pub fn x() {}\n");

        // Verify journal snapshots remain intact and explicit rollback_committed_batch restores exact bytes.
        let rb_report =
            gw.rollback_committed_batch(report.batch_id).expect("explicit rollback_committed_batch succeeds");
        assert!(rb_report.all_restored);
        assert!(rb_report.conflicts.is_empty());
        assert_eq!(fx.read_disk("src/a.rs"), orig_a);
        assert_eq!(fx.read_disk("src/b.rs"), orig_b);
        assert_eq!(compute_blake3(&fx.read_disk("src/a.rs")).0, compute_blake3(orig_a).0);
        assert!(!fx.workspace_root.join("src/new_file.rs").exists());
    }
}

#[test]
fn batch_preflight_timeout_marked_skipped_without_failing_or_rolling_back() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn a() -> i32 { 1 }\n");
    fx.seed_file("src/b.rs", b"pub fn b() -> i32 { 2 }\n");

    let checker = Arc::new(FakePreflightChecker::new(TierCheckResult::Passed, TierCheckResult::TimedOut));
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker.clone());

    let report = in_batch(&mut gw, BatchOptions::with_two_tier(), |batch| {
        let ra = batch.read("src/a.rs", ReadOptions::default())?;
        let rb = batch.read("src/b.rs", ReadOptions::default())?;
        batch.edit(
            "src/a.rs",
            vec![EditHunk { start: 1, end: 1, old_anchor: "1".to_owned(), new_text: "99".to_owned() }],
            &ra.rev_short,
        )?;
        batch.edit(
            "src/b.rs",
            vec![EditHunk { start: 1, end: 1, old_anchor: "{ 2 }".to_owned(), new_text: "{ 88 }".to_owned() }],
            &rb.rev_short,
        )?;
        Ok(())
    })
    .expect("timeout must be marked skipped and NOT fail or roll back");

    let pf = report.preflight.expect("preflight outcome");
    assert_eq!(pf.tier1_status, PreflightStatus::Passed);
    assert_eq!(pf.tier2_status, PreflightStatus::Skipped);
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert!(pf.allow_squash);
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);

    // Writes remain applied on disk and squash is allowed.
    assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 { 99 }\n");
    assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 { 88 }\n");
}

#[test]
fn repeated_tool_sessions_and_preflights_reuse_one_internal_device() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    for i in 0..3 {
        let root = fx.workspace_root.join(format!("workspace-{i}"));
        fs::create_dir(&root).unwrap();
        let mut gw = ToolGateway::with_checker(
            root,
            store.clone(),
            HarnessFeatures { enable_silent_preflight: true, ..Default::default() },
            Arc::new(FakePreflightChecker::new(TierCheckResult::Passed, TierCheckResult::Passed)),
        );
        let (workspace_id, session_id) = gw.bootstrap_session().unwrap();
        // Exercise the same no-input fallback as a runtime-attached gateway.
        gw.attach_session(workspace_id, session_id.clone());
        for j in 0..2 {
            in_batch(&mut gw, BatchOptions::with_two_tier(), |g| {
                g.write(&format!("change-{j}.rs"), "fn main() {}\n", WriteOptions::default())
            })
            .unwrap();
        }
        let counts: (i64, i64) = store
            .read_with(|c| {
                Ok((
                    c.query_row("SELECT COUNT(*) FROM device", [], |r| r.get(0))?,
                    c.query_row(
                        "SELECT COUNT(*) FROM event WHERE stream_id = ?1 AND type = 'file.preflight'",
                        [session_id.as_str()],
                        |r| r.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(counts, (1, 2));
    }
}

#[test]
fn readonly_batch_without_squash_reports_readonly_tx_no_auto_squash() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"pub fn keep() {}\n");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let _b1 = gw.begin_batch(BatchOptions::default()).expect("begin readonly batch");
    let _r = gw.read("src/lib.rs", ReadOptions::default()).expect("read during batch");
    let rep1 = gw.commit_batch().expect("commit readonly batch");
    assert!(!rep1.squash_allowed);
    assert_eq!(rep1.rejection_code, Some(RejectionCode::ReadonlyTxNoAutoSquash));

    let _b2 = gw
        .begin_batch(BatchOptions { squash_transaction: true, ..BatchOptions::default() })
        .expect("begin explicit squash batch");
    let rep2 = gw.commit_batch().expect("commit squash batch");
    assert!(rep2.squash_allowed);
    assert_eq!(rep2.rejection_code, None);
}

#[test]
fn default_preflight_persists_a_real_syntax_pass_without_a_compiler() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::ultra_saver());
    gw.bootstrap_session().unwrap();
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("valid.json", r#"{"valid":true}"#, WriteOptions::default()).unwrap();
    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Passed);
    assert_eq!(pf.tier1_status, PreflightStatus::Passed);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(report.squash_allowed);
    assert!(pf.diagnostics.is_empty());
    let id = &gw.journal().entries()[0].change_id;
    assert_eq!(store.get_file_change_status(id).unwrap(), Some(("applied".into(), "passed".into())));

    // The direct gate and ToolGateway's thread-bounded gate report the same tiers.
    let direct = syntax_gate(
        &SyntaxPreflightChecker::default(),
        &fx.workspace_root,
        &[TouchedFile {
            path_display: "valid.json".into(),
            abs_path: fx.workspace_root.join("valid.json"),
            operation: ChangeOperation::Create,
        }],
    );
    assert_eq!((direct.status, direct.tier2_status), (pf.status, pf.tier2_status));
}

#[test]
fn default_preflight_real_failure_is_not_hidden_by_a_later_unsupported_file() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::ultra_saver());
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("bad.json", "{]", WriteOptions::default()).unwrap();
    gw.write("notes.txt", "no checker", WriteOptions::default()).unwrap();

    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!((pf.status, pf.tier1_status), (PreflightStatus::Failed, PreflightStatus::Failed));
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert_eq!(report.rejection_code, Some(RejectionCode::PreflightFailedNoSquash));
    assert!(!report.squash_allowed);
    assert_eq!(pf.diagnostics.len(), 1);
    assert_eq!(pf.diagnostics[0].path.as_deref(), Some("bad.json"));
    assert_eq!(fx.read_disk("bad.json"), b"{]"); // existing policy: writes stay landed
}

#[test]
fn default_preflight_does_not_pass_a_batch_with_a_missing_input() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::ultra_saver());
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("ok.json", "{}", WriteOptions::default()).unwrap();
    gw.write("gone.json", "[]", WriteOptions::default()).unwrap();
    fs::remove_file(fx.workspace_root.join("gone.json")).unwrap();

    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert_eq!(pf.tier1_status, PreflightStatus::Skipped);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(report.squash_allowed);
}

#[test]
fn mixed_preflight_persists_independent_results_without_weakening_the_gate() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::ultra_saver());
    gw.bootstrap_session().unwrap();
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    for (path, text) in [("ok.json", "{}"), ("notes.md", "# notes"), ("bad.json", "{")] {
        gw.write(path, text, WriteOptions::default()).unwrap();
    }
    let report = gw.commit_batch().unwrap();
    assert!(!report.squash_allowed);
    assert_eq!(report.preflight.unwrap().status, PreflightStatus::Failed);
    assert_eq!(report.diagnostics.len(), 1);
    assert_eq!(report.diagnostics[0].path.as_deref(), Some("bad.json"));
    let entries = gw.journal().entries();
    assert_eq!(entries.len(), 3);
    let store = fx.open_store();
    for (entry, status) in
        entries.iter().zip([PreflightStatus::Passed, PreflightStatus::Skipped, PreflightStatus::Failed])
    {
        assert_eq!(entry.preflight_status, status);
        assert_eq!(
            store.get_file_change_status(&entry.change_id).unwrap(),
            Some(("applied".to_owned(), status.as_str().to_owned()))
        );
    }
}

#[derive(Default)]
struct ChecksSeen {
    running: usize,
    most_at_once: usize,
    finished: Vec<String>,
}

/// Calls every file broken. `0.rs` only finishes once `first_waits_for` has, or after two seconds.
struct BrokenFiles {
    first_waits_for: &'static str,
    seen: Mutex<ChecksSeen>,
    changed: Condvar,
}

impl SyntaxToolRunner for BrokenFiles {
    fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome {
        let name = check.file.file_name().unwrap().to_str().unwrap().to_owned();
        let mut seen = self.seen.lock().unwrap();
        seen.running += 1;
        seen.most_at_once = seen.most_at_once.max(seen.running);
        // The others stay just long enough to pile up.
        let first = name == "0.rs";
        let limit = Duration::from_millis(if first { 2000 } else { 30 });
        let (mut seen, _) = self
            .changed
            .wait_timeout_while(seen, limit, |seen| {
                !first || !seen.finished.iter().any(|done| done == self.first_waits_for)
            })
            .unwrap();
        seen.running -= 1;
        seen.finished.push(name);
        self.changed.notify_all();
        SyntaxToolOutcome::Failed { line: Some(1), message: "broken".to_owned() }
    }
}

fn check_broken_files(
    count: usize,
    first_waits_for: &'static str,
    tier1_timeout: Duration,
) -> (usize, Vec<String>, Vec<PreflightStatus>, bool) {
    let fx = TestFixture::new();
    let runner = Arc::new(BrokenFiles { first_waits_for, seen: Default::default(), changed: Condvar::new() });
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let checker = SyntaxPreflightChecker::with_runner(runner.clone());
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, Arc::new(checker));
    gw.begin_batch(BatchOptions { tier1_timeout, ..Default::default() }).unwrap();
    for index in 0..count {
        gw.write(&format!("{index}.rs"), "pub fn f() {\n", WriteOptions::default()).unwrap();
    }
    let report = gw.commit_batch().unwrap();
    let most_at_once = runner.seen.lock().unwrap().most_at_once;
    let reported = report.diagnostics.iter().filter_map(|found| found.path.clone()).collect();
    let statuses = gw.journal().entries().iter().map(|entry| entry.preflight_status).collect();
    (most_at_once, reported, statuses, report.squash_allowed)
}

#[test]
fn preflight_checks_a_few_files_at_once_and_reports_them_in_order() {
    let (most_at_once, reported, statuses, squash_allowed) = check_broken_files(8, "1.rs", Duration::from_secs(20));
    assert!((2..=4).contains(&most_at_once), "{most_at_once} checks ran at once");
    assert_eq!(reported, (0..8).map(|index| format!("{index}.rs")).collect::<Vec<_>>());
    assert_eq!(statuses, [PreflightStatus::Failed; 8]);
    assert!(!squash_allowed);
}

#[test]
fn preflight_that_times_out_on_one_file_still_reports_the_others() {
    let (_, reported, statuses, squash_allowed) = check_broken_files(4, "nothing", Duration::from_secs(1));
    assert_eq!(reported, ["1.rs", "2.rs", "3.rs"]);
    let failed = PreflightStatus::Failed;
    assert_eq!(statuses, [PreflightStatus::Skipped, failed, failed, failed]);
    assert!(!squash_allowed);
}

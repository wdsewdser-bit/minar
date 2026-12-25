//! A store and a workspace in a temporary directory, and a check after a batch with fixed answers.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_tools::{
    run_preflight_gate, BatchOptions, ChangeJournal, EditHunk, PreflightChecker, SyntaxPreflightChecker,
    TierCheckResult, TierLimit, ToolGateway, ToolsError, TouchedFile, WriteOptions,
};
use harness_types::{HarnessFeatures, SessionId, WorkspaceId};
use tempfile::TempDir;

/// Test fixture harness: builds isolated store root and workspace root inside TempDir.
pub(super) struct TestFixture {
    pub(super) _tmp: TempDir,
    pub(super) store_root: PathBuf,
    pub(super) workspace_root: PathBuf,
}

impl TestFixture {
    pub(super) fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let store_root = tmp.path().join("store");
        let workspace_root = tmp.path().join("workspace");
        fs::create_dir_all(&store_root).expect("create store dir");
        fs::create_dir_all(workspace_root.join("src/nested")).expect("create src/nested");
        fs::create_dir_all(workspace_root.join("target")).expect("create target dir");

        Self { _tmp: tmp, store_root, workspace_root }
    }

    pub(super) fn seed_file(&self, rel: &str, content: &[u8]) {
        let full = self.workspace_root.join(rel);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).expect("mkdir parent");
        }
        fs::write(full, content).expect("seed file");
    }

    pub(super) fn read_disk(&self, rel: &str) -> Vec<u8> {
        fs::read(self.workspace_root.join(rel)).expect("read disk file")
    }

    pub(super) fn open_store(&self) -> Store {
        Store::open(StoreConfig::new(&self.store_root)).expect("open store")
    }

    pub(super) fn gateway(&self) -> ToolGateway {
        ToolGateway::new(&self.workspace_root, self.open_store(), HarnessFeatures::default())
    }

    /// A gateway whose batches end with this checker.
    pub(super) fn gateway_checked_by(&self, checker: Arc<dyn PreflightChecker>) -> ToolGateway {
        ToolGateway::with_checker(&self.workspace_root, self.open_store(), HarnessFeatures::default(), checker)
    }
}

/// Write whatever the file holds.
pub(super) fn forced() -> WriteOptions {
    WriteOptions { expected_rev: None, force: true }
}

/// An edit of one place.
pub(super) fn one_hunk(start: usize, end: usize, old_anchor: &str, new_text: &str) -> Vec<EditHunk> {
    vec![EditHunk { start, end, old_anchor: old_anchor.to_owned(), new_text: new_text.to_owned() }]
}

/// Runs `work` as one batch: an error undoes what it wrote, success ends in the check.
pub(super) fn in_batch<T>(
    gw: &mut ToolGateway,
    options: BatchOptions,
    work: impl FnOnce(&mut ToolGateway) -> Result<T, ToolsError>,
) -> Result<harness_tools::BatchReport, ToolsError> {
    gw.begin_batch(options)?;
    match work(gw) {
        Ok(_) => gw.commit_batch(),
        Err(error) => {
            assert!(gw.rollback_batch()?.all_restored);
            Err(error)
        }
    }
}

/// A checker with fixed answers for both tiers; it starts no process.
pub(super) struct FakePreflightChecker {
    pub(super) tier1_result: TierCheckResult,
    pub(super) tier2_result: TierCheckResult,
    pub(super) tier1_calls: AtomicUsize,
    pub(super) tier2_calls: AtomicUsize,
    pub(super) seen_touched_batches: Mutex<Vec<Vec<String>>>,
}

impl FakePreflightChecker {
    pub(super) fn new(tier1_result: TierCheckResult, tier2_result: TierCheckResult) -> Self {
        Self {
            tier1_result,
            tier2_result,
            tier1_calls: AtomicUsize::new(0),
            tier2_calls: AtomicUsize::new(0),
            seen_touched_batches: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn tier1_count(&self) -> usize {
        self.tier1_calls.load(Ordering::SeqCst)
    }

    pub(super) fn tier2_count(&self) -> usize {
        self.tier2_calls.load(Ordering::SeqCst)
    }

    pub(super) fn batches(&self) -> Vec<Vec<String>> {
        self.seen_touched_batches.lock().unwrap().clone()
    }
}

impl PreflightChecker for FakePreflightChecker {
    fn check_tier1(&self, _root: &Path, touched_files: &[TouchedFile], _limit: &TierLimit) -> TierCheckResult {
        self.tier1_calls.fetch_add(1, Ordering::SeqCst);
        let paths = touched_files.iter().map(|f| f.path_display.clone()).collect();
        self.seen_touched_batches.lock().unwrap().push(paths);
        self.tier1_result.clone()
    }

    fn check_tier2(&self, _root: &Path, _files: &[TouchedFile], _limit: &TierLimit) -> TierCheckResult {
        self.tier2_calls.fetch_add(1, Ordering::SeqCst);
        self.tier2_result.clone()
    }
}

/// The gate of a batch without a compile tier.
pub(super) fn syntax_gate(
    checker: &SyntaxPreflightChecker,
    root: &Path,
    files: &[TouchedFile],
) -> harness_tools::PreflightOutcome {
    let limit = Duration::from_secs(10);
    let checker: Arc<dyn PreflightChecker> = Arc::new(checker.clone());
    run_preflight_gate(&checker, root, files, limit, true, limit)
}

pub(super) fn journal_of(fx: &TestFixture, workspace: &WorkspaceId, session: &SessionId) -> ChangeJournal {
    let mut journal = ChangeJournal::new(fx.open_store());
    journal.attach_session(workspace.clone(), session.clone());
    journal
}

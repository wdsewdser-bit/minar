//! Silent check of a batch of written files, in two tiers.
//!
//! Tier 1 looks at the syntax and lets a file pass when in doubt: "skipped" is always better than a wrong "failed".
//! - .rs goes to rustfmt through stdin, with the edition of its Cargo.toml (2021 if there is none). It gets no path,
//!   because rustfmt would then look for `mod` files that may not exist yet.
//! - .js, .mjs and .cjs go to `node --check`.
//! - The external programs have a time limit; one that is stopped counts as skipped. Only a clear syntax error is a
//!   failure.
//! - Without the program a careful lexical check takes over; other languages are skipped.
//!
//! Tier 2 compiles the Rust targets that were touched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::jobs::CancelToken;
use crate::journal::ChangeOperation;

mod balance;
mod checker;
mod command;
mod compile;
mod json;
mod syntax;

pub(crate) use checker::has_syntax_check;
pub use checker::SyntaxPreflightChecker;
pub use command::{run_command_until, CommandExecOutcome};
pub use compile::{parse_cargo_short_diagnostics, parse_tsc_diagnostics};
pub use json::broken_json_since;
pub use syntax::{
    classify_node_output, classify_rustfmt_output, detect_rust_edition, safe_cli_path_arg, SyntaxCheck,
    SyntaxToolOutcome, SyntaxToolRunner, SystemSyntaxToolRunner, DEFAULT_SYNTAX_TOOL_TIMEOUT,
};

/// Preflight execution status (aligned with SQLite file_change.preflight_status).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightStatus {
    /// Preflight checks passed.
    Passed,
    /// Real syntax or compiler error detected.
    Failed,
    /// Marked skipped on timeout, missing reliable checker, or uncertain syntax (non-blocking).
    Skipped,
    /// Preflight disabled or not executed.
    NotRun,
}

impl PreflightStatus {
    /// Return canonical DB string value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::NotRun => "not_run",
        }
    }
}

/// Summary of a file touched within a batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedFile {
    pub path_display: String,
    pub abs_path: PathBuf,
    pub operation: ChangeOperation,
}

/// Single diagnostic entry emitted by Tier 1 or Tier 2 checker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightDiagnostic {
    pub tier: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
}

/// Raw execution result of a single preflight tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TierCheckResult {
    Passed,
    Skipped,
    Failed { diagnostics: Vec<PreflightDiagnostic> },
    TimedOut,
}

/// Complete batch preflight outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightOutcome {
    pub status: PreflightStatus,
    pub tier1_status: PreflightStatus,
    pub tier2_status: PreflightStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PreflightDiagnostic>,
    #[serde(alias = "elapsed_ms")]
    pub duration_ms: u64,
    /// Whether Rewind-Squash is allowed.
    pub allow_squash: bool,
}

/// The directories from the one of `file` up to the workspace root. A file elsewhere gets the root last.
fn dirs_up_to_root<'a>(workspace_root: &'a Path, file: &'a Path) -> impl Iterator<Item = &'a Path> {
    file.ancestors().skip(1).take_while(move |dir| *dir != workspace_root).chain([workspace_root])
}

/// The status of each file of a batch, by its path as the model wrote it.
pub type FileResults = Arc<Mutex<HashMap<String, PreflightStatus>>>;

/// What bounds one tier: a deadline, a cancellation, and a place for findings that a timeout must not lose.
#[derive(Clone)]
pub struct TierLimit {
    deadline: Instant,
    cancel: CancelToken,
    found: Arc<Mutex<Vec<PreflightDiagnostic>>>,
}

impl TierLimit {
    fn new(timeout: Duration) -> Self {
        Self { deadline: Instant::now() + timeout, cancel: CancelToken::new(), found: Arc::default() }
    }

    fn is_up(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }

    fn report(&self, finding: PreflightDiagnostic) {
        self.found.lock().expect("preflight findings").push(finding);
    }

    fn findings(&self) -> Vec<PreflightDiagnostic> {
        self.found.lock().expect("preflight findings").clone()
    }

    /// The result of a tier that ends here. What it found counts, even if its time is up.
    fn result(&self, any_skipped: bool) -> TierCheckResult {
        let diagnostics = self.findings();
        if !diagnostics.is_empty() {
            TierCheckResult::Failed { diagnostics }
        } else if self.is_up() {
            TierCheckResult::TimedOut
        } else if any_skipped {
            TierCheckResult::Skipped
        } else {
            TierCheckResult::Passed
        }
    }
}

/// The two tiers of the check. Tests replace it to do without compilers.
pub trait PreflightChecker: Send + Sync + 'static {
    /// The checker of one batch: it puts the status of each file into `files`, and has a second tier if `compile` is
    /// set. None if it cannot tell the files apart; then they all get the status of the batch.
    fn for_batch(&self, _files: FileResults, _compile: bool) -> Option<Arc<dyn PreflightChecker>> {
        None
    }

    /// First tier: the syntax of each file.
    fn check_tier1(&self, workspace_root: &Path, files: &[TouchedFile], limit: &TierLimit) -> TierCheckResult;

    /// Whether there is a second tier. Without one its status is NotRun and not Skipped.
    fn has_tier2(&self) -> bool {
        true
    }

    /// Second tier: compilers and type checks.
    fn check_tier2(&self, workspace_root: &Path, files: &[TouchedFile], limit: &TierLimit) -> TierCheckResult;
}

/// Checks the files of a batch: their syntax, and then with the compilers if `run_tier2` is set and there are any.
pub fn run_preflight_gate(
    checker: &Arc<dyn PreflightChecker>,
    workspace_root: &Path,
    files: &[TouchedFile],
    tier1_timeout: Duration,
    run_tier2: bool,
    tier2_timeout: Duration,
) -> PreflightOutcome {
    use PreflightStatus::{Failed, NotRun, Passed, Skipped};
    let started = Instant::now();
    let (mut tier1_status, mut tier2_status, mut diagnostics) = (NotRun, NotRun, Vec::new());
    if !files.is_empty() {
        (tier1_status, diagnostics) = run_tier(checker, 1, workspace_root, files, tier1_timeout);
        if tier1_status != Failed && run_tier2 && checker.has_tier2() {
            (tier2_status, diagnostics) = run_tier(checker, 2, workspace_root, files, tier2_timeout);
        }
    }
    let tiers = [tier1_status, tier2_status];
    let status = [Failed, Skipped, Passed].into_iter().find(|status| tiers.contains(status)).unwrap_or(NotRun);
    if status == Skipped {
        diagnostics.push(PreflightDiagnostic {
            tier: 0,
            path: None,
            line: None,
            message: "PRECHECK_SKIPPED: syntax/compiler check unavailable, unsupported, or timed out; not a successful validation".into(),
        });
    }
    PreflightOutcome {
        status,
        tier1_status,
        tier2_status,
        diagnostics,
        duration_ms: started.elapsed().as_millis() as u64,
        allow_squash: status != Failed,
    }
}

/// Runs one tier on a thread of its own, so that a check that hangs cannot hold up the batch.
fn run_tier(
    checker: &Arc<dyn PreflightChecker>,
    tier: u8,
    workspace_root: &Path,
    files: &[TouchedFile],
    timeout: Duration,
) -> (PreflightStatus, Vec<PreflightDiagnostic>) {
    let limit = TierLimit::new(timeout);
    let (done, result) = mpsc::channel();
    let work = {
        let (checker, limit) = (Arc::clone(checker), limit.clone());
        let (root, files) = (workspace_root.to_path_buf(), files.to_vec());
        move || {
            let _ = done.send(match tier {
                1 => checker.check_tier1(&root, &files, &limit),
                _ => checker.check_tier2(&root, &files, &limit),
            });
        }
    };
    let result = match std::thread::Builder::new().name(format!("preflight-tier{tier}")).spawn(work) {
        Ok(_) => result.recv_timeout(timeout).unwrap_or(TierCheckResult::TimedOut),
        Err(_) => TierCheckResult::Skipped,
    };
    // Ends the tools of a check that is still running.
    limit.cancel.cancel();
    let (status, mut found) = match result {
        TierCheckResult::Failed { diagnostics } => (PreflightStatus::Failed, diagnostics),
        TierCheckResult::Passed => (PreflightStatus::Passed, Vec::new()),
        TierCheckResult::Skipped | TierCheckResult::TimedOut => match limit.findings() {
            // What a check had found when its time was up fails the batch all the same.
            found if !found.is_empty() => (PreflightStatus::Failed, found),
            _ => (PreflightStatus::Skipped, Vec::new()),
        },
    };
    if tier == 1 {
        // The files finish in any order.
        found.sort_by_key(|entry| files.iter().rposition(|file| Some(&file.path_display) == entry.path.as_ref()));
    }
    (status, found)
}

#[cfg(test)]
mod tests;

//! The checker of the product: a tool for each file in the first tier, compilers in the second.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::de::IgnoredAny;

use super::balance::{check_delimiter_balance_conservative, LexicalBalance};
use super::compile::compile_touched;
use super::json::{jsonc_config, strip_jsonc};
use super::syntax::{SyntaxCheck, SyntaxToolOutcome, SyntaxToolRunner, SystemSyntaxToolRunner};
use super::{
    FileResults, PreflightChecker, PreflightDiagnostic, PreflightStatus, TierCheckResult, TierLimit, TouchedFile,
};
use crate::journal::ChangeOperation;

/// Whether the first tier can check the syntax of a file with this name.
pub(crate) fn has_syntax_check(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    matches!(extension.as_deref(), Some("json" | "js" | "mjs" | "cjs" | "rs" | "py" | "pyi" | "ts" | "mts" | "cts"))
}

/// Checks the syntax of each file with a tool, and compiles only if that is switched on.
#[derive(Clone)]
pub struct SyntaxPreflightChecker {
    pub(super) tool_runner: Arc<dyn SyntaxToolRunner>,
    pub(super) file_results: Option<FileResults>,
    pub(super) compile: bool,
    /// Where cargo puts its output, if not into the usual directory.
    pub(super) cargo_target_dir: Option<PathBuf>,
}

impl SyntaxPreflightChecker {
    pub fn with_runner(tool_runner: Arc<dyn SyntaxToolRunner>) -> Self {
        Self { tool_runner, file_results: None, compile: false, cargo_target_dir: None }
    }
}

impl Default for SyntaxPreflightChecker {
    fn default() -> Self {
        Self::with_runner(Arc::new(SystemSyntaxToolRunner))
    }
}

impl PreflightChecker for SyntaxPreflightChecker {
    fn for_batch(&self, files: FileResults, compile: bool) -> Option<Arc<dyn PreflightChecker>> {
        Some(Arc::new(Self { file_results: Some(files), compile: self.compile || compile, ..self.clone() }))
    }

    /// A few threads check one file each. The status of a file is noted when its check ends, so files that nobody got
    /// to in time do not inherit a pass.
    fn check_tier1(&self, workspace_root: &Path, files: &[TouchedFile], limit: &TierLimit) -> TierCheckResult {
        const MAX_WORKERS: usize = 4;
        // A file that was written several times is checked once, with its last content.
        let last: HashMap<_, _> = files.iter().enumerate().map(|(index, file)| (&file.path_display, index)).collect();
        let next = AtomicUsize::new(0);
        let any_skipped = AtomicBool::new(false);
        let work = || loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(index) else { break };
            if limit.is_up() {
                break;
            }
            if last[&file.path_display] != index {
                continue;
            }
            let status = check_file(self.tool_runner.as_ref(), workspace_root, file, limit);
            if status != PreflightStatus::Failed && limit.is_up() {
                break;
            }
            if status == PreflightStatus::Skipped {
                any_skipped.store(true, Ordering::Relaxed);
            }
            if let Some(results) = &self.file_results {
                results.lock().expect("preflight files").insert(file.path_display.clone(), status);
            }
        };
        let width = std::thread::available_parallelism().map_or(2, usize::from).clamp(2, MAX_WORKERS).min(last.len());
        std::thread::scope(|scope| {
            for _ in 1..width {
                // This thread works through the files too, so a failed spawn only costs time.
                let _ = std::thread::Builder::new().spawn_scoped(scope, work);
            }
            work();
        });
        limit.result(any_skipped.into_inner())
    }

    fn has_tier2(&self) -> bool {
        self.compile
    }

    fn check_tier2(&self, workspace_root: &Path, files: &[TouchedFile], limit: &TierLimit) -> TierCheckResult {
        compile_touched(workspace_root, files, limit, self.cargo_target_dir.as_deref())
    }
}

/// Checks one file and reports what is wrong with it.
fn check_file(
    runner: &dyn SyntaxToolRunner,
    workspace_root: &Path,
    file: &TouchedFile,
    limit: &TierLimit,
) -> PreflightStatus {
    let path = file.abs_path.as_path();
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
    if ext.is_empty() || file.operation == ChangeOperation::Delete || !path.exists() {
        return PreflightStatus::Skipped;
    }
    let outcome = if ext == "json" {
        check_json(path)
    } else {
        let check =
            SyntaxCheck { workspace_root, file: path, ext: &ext, deadline: limit.deadline, cancel: &limit.cancel };
        match runner.check_syntax(&check) {
            SyntaxToolOutcome::Unavailable => check_delimiters(path, &ext),
            outcome => outcome,
        }
    };
    match outcome {
        SyntaxToolOutcome::Passed => PreflightStatus::Passed,
        SyntaxToolOutcome::Skipped | SyntaxToolOutcome::Unavailable => PreflightStatus::Skipped,
        SyntaxToolOutcome::Failed { line, message } => {
            limit.report(PreflightDiagnostic { tier: 1, path: Some(file.path_display.clone()), line, message });
            PreflightStatus::Failed
        }
    }
}

/// Strict JSON, or JSON with comments in the files that may have them. The latter is no verified pass.
fn check_json(path: &Path) -> SyntaxToolOutcome {
    let Ok(text) = std::fs::read_to_string(path) else {
        return SyntaxToolOutcome::Skipped;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let error = match serde_json::from_str::<IgnoredAny>(text) {
        Ok(_) => return SyntaxToolOutcome::Passed,
        Err(_) if jsonc_config(path) => match serde_json::from_slice::<IgnoredAny>(&strip_jsonc(text)) {
            Ok(_) => return SyntaxToolOutcome::Skipped,
            Err(error) => error,
        },
        Err(error) => error,
    };
    SyntaxToolOutcome::Failed { line: Some(error.line()), message: format!("invalid JSON: {error}") }
}

/// The check of Rust and JavaScript without their tools.
fn check_delimiters(path: &Path, ext: &str) -> SyntaxToolOutcome {
    if !matches!(ext, "rs" | "js" | "mjs" | "cjs") {
        return SyntaxToolOutcome::Skipped;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return SyntaxToolOutcome::Skipped;
    };
    match check_delimiter_balance_conservative(&text, ext == "rs") {
        LexicalBalance::Clean => SyntaxToolOutcome::Passed,
        LexicalBalance::Uncertain => SyntaxToolOutcome::Skipped,
        LexicalBalance::Error { line, message } => SyntaxToolOutcome::Failed { line: Some(line), message },
    }
}

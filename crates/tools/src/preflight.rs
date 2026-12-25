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
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::jobs::CancelToken;
use crate::journal::ChangeOperation;
use crate::process_tree::{run_command_in_job, ProcessTreeRunConfig, ProcessTreeStatus};

pub const DEFAULT_SYNTAX_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the first tier can check the syntax of a file with this name.
pub(crate) fn has_syntax_check(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    matches!(extension.as_deref(), Some("json" | "js" | "mjs" | "cjs" | "rs" | "py" | "pyi" | "ts" | "mts" | "cts"))
}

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

/// Single-file outcome from a native syntax tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxToolOutcome {
    /// Confirmed syntactically valid.
    Passed,
    /// Confirmed real syntax error.
    Failed { line: Option<usize>, message: String },
    /// Timed out, missing component, or non-syntax failure -> treat as Skipped without failing.
    Skipped,
    /// Binary missing or language has no native runner configured.
    Unavailable,
}

/// One file whose syntax is to be checked.
pub struct SyntaxCheck<'a> {
    pub workspace_root: &'a Path,
    pub file: &'a Path,
    /// Its extension in lower case.
    pub ext: &'a str,
    pub deadline: Instant,
    pub cancel: &'a CancelToken,
}

/// Checks the syntax of one file. Tests replace it to do without node and rustfmt.
pub trait SyntaxToolRunner: Send + Sync + 'static {
    fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome;
}

/// How an external program ended.
#[derive(Clone, Debug)]
pub enum CommandExecOutcome {
    Completed { status: ExitStatus, stdout: String, stderr: String },
    NotFound,
    TimedOut,
    SpawnFailed,
}

/// Runs an external program until `deadline`. Its end is also the end of every process that it started.
pub fn run_command_until(
    cmd: Command,
    stdin: Option<&[u8]>,
    deadline: Instant,
    cancel: &CancelToken,
) -> CommandExecOutcome {
    let time_is_up = || cancel.is_cancelled() || Instant::now() >= deadline;
    if time_is_up() {
        return CommandExecOutcome::TimedOut;
    }
    let config = ProcessTreeRunConfig {
        timeout: deadline.saturating_duration_since(Instant::now()),
        deadline: Some(deadline),
        stdin_bytes: stdin.map(<[u8]>::to_vec),
        ..ProcessTreeRunConfig::default()
    };
    match run_command_in_job(cmd, config, cancel, None) {
        // A program that ends just as its time is up has no result either.
        Ok(out) if out.status != ProcessTreeStatus::Completed || time_is_up() => CommandExecOutcome::TimedOut,
        Ok(out) => match out.exit_status {
            Some(status) => CommandExecOutcome::Completed { status, stdout: out.stdout.text, stderr: out.stderr.text },
            None => CommandExecOutcome::SpawnFailed,
        },
        Err(err) if err.kind() == ErrorKind::NotFound => CommandExecOutcome::NotFound,
        Err(_) => CommandExecOutcome::SpawnFailed,
    }
}

/// Classify rustfmt stderr: Failed only on clear parser syntax errors; otherwise Skipped.
pub fn classify_rustfmt_output(status_success: bool, stderr: &str) -> SyntaxToolOutcome {
    if status_success {
        return SyntaxToolOutcome::Passed;
    }
    if stderr.contains("is not installed")
        || stderr.contains("failed to resolve mod")
        || stderr.contains("no such subcommand")
        || stderr.contains("unknown toolchain")
    {
        return SyntaxToolOutcome::Skipped;
    }
    if stderr.contains("error:") && stderr.contains("-->") {
        let line = parse_rustfmt_error_line(stderr);
        let message = stderr
            .lines()
            .find(|l| l.trim_start().starts_with("error"))
            .unwrap_or("Rust syntax check failed")
            .trim()
            .to_owned();
        return SyntaxToolOutcome::Failed { line, message };
    }
    SyntaxToolOutcome::Skipped
}

/// Classify node --check stderr: Failed only on explicit SyntaxError; otherwise Skipped.
pub fn classify_node_output(status_success: bool, stderr: &str) -> SyntaxToolOutcome {
    if status_success {
        return SyntaxToolOutcome::Passed;
    }
    if stderr.contains("SyntaxError") {
        let line = parse_node_error_line(stderr);
        let message =
            stderr.lines().find(|l| l.contains("SyntaxError")).unwrap_or("JavaScript syntax error").trim().to_owned();
        return SyntaxToolOutcome::Failed { line, message };
    }
    SyntaxToolOutcome::Skipped
}

/// The directories from the one of `file` up to the workspace root. A file elsewhere gets the root last.
fn dirs_up_to_root<'a>(workspace_root: &'a Path, file: &'a Path) -> impl Iterator<Item = &'a Path> {
    file.ancestors().skip(1).take_while(move |dir| *dir != workspace_root).chain([workspace_root])
}

/// The Rust edition of the nearest Cargo.toml that names one, else 2021.
pub fn detect_rust_edition(workspace_root: &Path, file: &Path) -> String {
    dirs_up_to_root(workspace_root, file)
        .find_map(|dir| parse_edition_from_cargo_toml(&std::fs::read_to_string(dir.join("Cargo.toml")).ok()?))
        .unwrap_or_else(|| "2021".to_owned())
}

fn parse_edition_from_cargo_toml(content: &str) -> Option<String> {
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix("edition") {
            let after_eq = rest.trim_start().strip_prefix('=')?;
            let val = after_eq.trim().trim_matches('"').trim_matches('\'');
            if matches!(val, "2015" | "2018" | "2021" | "2024") {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Make a file path safe against '-' flag injection (prepend './' when starting with '-').
pub fn safe_cli_path_arg(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with('-') {
        PathBuf::from(format!("./{s}"))
    } else {
        path.to_path_buf()
    }
}

/// The syntax tools of this machine: `node --check`, `rustfmt`, Python, and the TypeScript parser of Node.
///
/// Only a SyntaxError of node is a failure. A .js file without a `type` in the nearest package.json is parsed as
/// CommonJS first and then as a module.
#[derive(Clone, Debug)]
pub struct SystemSyntaxToolRunner;

impl SyntaxToolRunner for SystemSyntaxToolRunner {
    fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome {
        match check.ext {
            "js" | "mjs" | "cjs" => run_node_check(check),
            "rs" => run_rustfmt_check(check),
            "py" | "pyi" => run_source_parser(check, true),
            "ts" | "mts" | "cts" => run_source_parser(check, false),
            _ => SyntaxToolOutcome::Unavailable,
        }
    }
}

/// Runs a syntax tool; `classify` reads whether it succeeded and what it wrote to stderr.
fn run_syntax_tool(
    check: &SyntaxCheck,
    cmd: Command,
    stdin: Option<&[u8]>,
    classify: impl Fn(bool, &str) -> SyntaxToolOutcome,
) -> SyntaxToolOutcome {
    match run_command_until(cmd, stdin, check.deadline, check.cancel) {
        CommandExecOutcome::Completed { status, stderr, .. } => classify(status.success(), &stderr),
        CommandExecOutcome::NotFound => SyntaxToolOutcome::Unavailable,
        CommandExecOutcome::TimedOut | CommandExecOutcome::SpawnFailed => SyntaxToolOutcome::Skipped,
    }
}

// Parse source bytes only. No imports of the target, project plugins, emitted
// files or type checking. An absent/older parser must never report a pass.
fn run_source_parser(check: &SyntaxCheck, python: bool) -> SyntaxToolOutcome {
    const PY: &str = r#"
import sys
try:
    compile(sys.stdin.buffer.read(), '<input>', 'exec', dont_inherit=True)
except SyntaxError as e:
    print('parse:%d:%s' % (e.lineno or 0, e.msg), file=sys.stderr)
    sys.exit(1)
"#;
    // Node --check parses .ts as JavaScript on some hosts. Use the built-in
    // TypeScript parser directly; transform mode also accepts enums.
    const TS: &str = r#"
const {stripTypeScriptTypes} = require('node:module');
if (typeof stripTypeScriptTypes !== 'function') process.exit(2);
try {
    stripTypeScriptTypes(require('node:fs').readFileSync(0, 'utf8'), {mode:'transform'});
} catch (e) {
    if (e.code === 'ERR_INVALID_TYPESCRIPT_SYNTAX') console.error('parse:0:' + e.message);
    process.exitCode = 1;
}
"#;
    let Ok(source) = std::fs::read(check.file) else {
        return SyntaxToolOutcome::Skipped;
    };
    if !python && std::str::from_utf8(&source).is_err() {
        return SyntaxToolOutcome::Skipped;
    }
    let command = if python {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    } else {
        harness_process::node_bin()
    };
    let mut cmd = harness_process::command(command);
    if python {
        cmd.args(["-I", "-S", "-c", PY]);
    } else {
        cmd.args(["--no-warnings", "-e", TS]);
    }
    run_syntax_tool(check, cmd, Some(&source), |success, stderr| {
        if success {
            return SyntaxToolOutcome::Passed;
        }
        let Some((line, message)) = stderr.lines().find_map(|s| s.strip_prefix("parse:")?.split_once(':')) else {
            return SyntaxToolOutcome::Skipped;
        };
        SyntaxToolOutcome::Failed {
            line: line.parse::<usize>().ok().filter(|n| *n > 0),
            message: crate::output_limit::first_chars(message, 512).to_owned(),
        }
    })
}

/// Whether the nearest package.json tells Node how to read its .js files.
fn declares_module_type(file_path: &Path) -> bool {
    file_path
        .ancestors()
        .skip(1)
        .find_map(|dir| std::fs::read(dir.join("package.json")).ok())
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .is_some_and(|package| matches!(package["type"].as_str(), Some("module" | "commonjs")))
}

fn run_node_check(check: &SyntaxCheck) -> SyntaxToolOutcome {
    // Without a package type Node has to guess what a .js is, and --check then exits 0 at the first
    // import or export without parsing the rest. Parse those as CommonJS, then as a module.
    const UNTYPED_JS: &str = r#"
const vm = require('node:vm');
const src = require('node:fs').readFileSync(0, 'utf8');
try {
    try {
        vm.compileFunction(src, ['exports', 'require', 'module', '__filename', '__dirname']);
    } catch (e) {
        if (!/import|export|await/.test(e.message)) throw e;
        new vm.SourceTextModule(src);
    }
} catch (e) {
    // Bundlers also take JSX, Flow types and decorators in .js. That is no proof of a broken file.
    if (/'<'/.test(e.message) || /@flow\b|^\s*@/m.test(src)) process.exit(2);
    throw e;
}
"#;
    let mut cmd = harness_process::command(harness_process::node_bin());
    let mut source = None;
    if check.ext == "js" && !declares_module_type(check.file) {
        let Ok(bytes) = std::fs::read(check.file) else {
            return SyntaxToolOutcome::Skipped;
        };
        cmd.args(["--no-warnings", "--experimental-vm-modules", "-e", UNTYPED_JS]);
        source = Some(bytes);
    } else {
        cmd.arg("--check").arg("--").arg(safe_cli_path_arg(check.file));
    }
    run_syntax_tool(check, cmd, source.as_deref(), classify_node_output)
}

fn run_rustfmt_check(check: &SyntaxCheck) -> SyntaxToolOutcome {
    let Ok(source) = std::fs::read(check.file) else {
        return SyntaxToolOutcome::Skipped;
    };
    // The source goes in through stdin and without its path, so that a `mod` without a file is no error.
    let mut cmd = harness_process::command("rustfmt");
    cmd.args(["--edition", &detect_rust_edition(check.workspace_root, check.file), "--emit", "stdout"]);
    run_syntax_tool(check, cmd, Some(&source), classify_rustfmt_output)
}

fn parse_node_error_line(stderr: &str) -> Option<usize> {
    let first = stderr.lines().next()?.trim();
    let (_, tail) = first.rsplit_once(':')?;
    tail.trim().parse::<usize>().ok()
}

fn parse_rustfmt_error_line(stderr: &str) -> Option<usize> {
    for line in stderr.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("-->") {
            let parts: Vec<&str> = rest.trim().rsplitn(3, ':').collect();
            if parts.len() >= 2 {
                if let Ok(ln) = parts[1].trim().parse::<usize>() {
                    return Some(ln);
                }
            }
        }
    }
    None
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

/// Checks the syntax of each file with a tool, and compiles only if that is switched on.
#[derive(Clone)]
pub struct SyntaxPreflightChecker {
    tool_runner: Arc<dyn SyntaxToolRunner>,
    file_results: Option<FileResults>,
    compile: bool,
    /// Where cargo puts its output, if not into the usual directory.
    cargo_target_dir: Option<PathBuf>,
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

/// The errors in the output of a compiler. `parse` splits a line into path, line number and message.
fn compiler_errors(
    output: &str,
    parse: impl Fn(&str) -> Option<(Option<&str>, Option<usize>, String)>,
) -> Vec<PreflightDiagnostic> {
    const MAX_ERRORS: usize = 50;
    let diagnostic = |(path, line, message): (Option<&str>, Option<usize>, String)| PreflightDiagnostic {
        tier: 2,
        path: path.map(|path| path.trim().replace('\\', "/")).filter(|path| !path.is_empty()),
        line,
        message: message.trim().to_owned(),
    };
    output.lines().filter_map(|line| parse(line.trim()).map(diagnostic)).take(MAX_ERRORS).collect()
}

/// Splits `path:line:column`.
fn path_and_line(place: &str) -> Option<(&str, usize)> {
    let (rest, column) = place.rsplit_once(':')?;
    let (path, line) = rest.rsplit_once(':')?;
    column.trim().parse::<usize>().ok()?;
    Some((path, line.trim().parse().ok()?))
}

/// Errors of `cargo check --message-format=short`: `path:line:column: error[code]: message`.
pub fn parse_cargo_short_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
    compiler_errors(output, |line| {
        if let Some((place, rest)) = line.split_once(": error").filter(|(_, rest)| rest.starts_with([':', '['])) {
            if let Some((path, number)) = path_and_line(place) {
                return Some((Some(path), Some(number), format!("error{rest}")));
            }
        }
        line.starts_with("error[E").then(|| (None, None, line.to_owned()))
    })
}

/// Errors of `tsc --noEmit --pretty false`: `path(line,column): error TS1: message`, or `path:line:column - error …`.
pub fn parse_tsc_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
    compiler_errors(output, |line| {
        if let Some((place, rest)) = line.split_once("): error TS") {
            if let Some((path, at)) = place.rsplit_once('(') {
                let number = at.split(',').next().and_then(|number| number.trim().parse().ok());
                return Some((Some(path), number, format!("error TS{rest}")));
            }
        }
        if let Some((place, rest)) = line.split_once(" - error TS") {
            if let Some((path, number)) = path_and_line(place) {
                return Some((Some(path), Some(number), format!("error TS{rest}")));
            }
        }
        line.starts_with("error TS").then(|| (None, None, line.to_owned()))
    })
}

fn resolve_tsc_program(tsconfig_dir: &Path, workspace_root: &Path) -> PathBuf {
    let names: &[&str] = if cfg!(windows) { &["tsc.cmd", "tsc"] } else { &["tsc"] };
    [tsconfig_dir, workspace_root]
        .iter()
        .flat_map(|dir| names.iter().map(|name| dir.join("node_modules").join(".bin").join(name)))
        .find(|local| local.is_file())
        .unwrap_or_else(|| PathBuf::from("tsc"))
}

/// Compiles the crates and the TypeScript projects that the files belong to.
fn compile_touched(
    workspace_root: &Path,
    files: &[TouchedFile],
    limit: &TierLimit,
    cargo_target_dir: Option<&Path>,
) -> TierCheckResult {
    let mut crates: Vec<&Path> = Vec::new();
    let mut projects: Vec<&Path> = Vec::new();
    for file in files {
        let lower = |part: Option<&std::ffi::OsStr>| part.unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        let (name, ext) = (lower(file.abs_path.file_name()), lower(file.abs_path.extension()));
        let nearest =
            |manifest: &str| dirs_up_to_root(workspace_root, &file.abs_path).find(|dir| dir.join(manifest).is_file());
        if ext == "rs" || name == "cargo.toml" {
            let whole = workspace_root.join("Cargo.toml").is_file().then_some(workspace_root);
            crates.extend(whole.or_else(|| nearest("Cargo.toml")));
        }
        if matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts") || name == "tsconfig.json" {
            projects.extend(nearest("tsconfig.json"));
        }
    }
    let mut commands: Vec<(Command, fn(&str) -> Vec<PreflightDiagnostic>)> = Vec::new();
    for dir in distinct(crates) {
        let mut cmd = harness_process::command("cargo");
        cmd.args(["check", "--message-format=short", "--color=never"]).current_dir(dir);
        if let Some(target_dir) = cargo_target_dir {
            cmd.arg("--target-dir").arg(target_dir).env("CARGO_TARGET_DIR", target_dir);
        }
        commands.push((cmd, parse_cargo_short_diagnostics));
    }
    for dir in distinct(projects) {
        let mut cmd = harness_process::command(resolve_tsc_program(dir, workspace_root));
        cmd.args(["--noEmit", "--pretty", "false"]).current_dir(dir);
        commands.push((cmd, parse_tsc_diagnostics));
    }

    let mut any_skipped = commands.is_empty();
    for (cmd, parse) in commands {
        match run_command_until(cmd, None, limit.deadline, &limit.cancel) {
            CommandExecOutcome::Completed { status, .. } if status.success() => {}
            CommandExecOutcome::Completed { stdout, stderr, .. } => {
                let errors = parse(&format!("{stdout}\n{stderr}"));
                // A compiler that fails without an error in the code says nothing about the code.
                any_skipped |= errors.is_empty();
                errors.into_iter().for_each(|error| limit.report(error));
            }
            CommandExecOutcome::TimedOut => break,
            CommandExecOutcome::NotFound | CommandExecOutcome::SpawnFailed => any_skipped = true,
        }
    }
    limit.result(any_skipped)
}

fn distinct(mut dirs: Vec<&Path>) -> Vec<&Path> {
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

// A relaxed parse must not turn a broken strict-JSON file (e.g. package.json)
// into Skipped + allow_squash. Limit this fallback to known JSONC consumers.
fn jsonc_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    let name = name.to_ascii_lowercase();
    name.starts_with("tsconfig.")
        || name.starts_with("jsconfig.")
        || (path.parent().and_then(Path::file_name).is_some_and(|s| s == ".vscode")
            && matches!(name.as_str(), "settings.json" | "launch.json" | "tasks.json" | "extensions.json"))
}

/// JSON files modified since `since` that do not parse even with comments and trailing commas allowed.
/// Bounded in time, file size and count, and honors .gitignore: a cheap reminder, not a full check.
pub fn broken_json_since(root: &Path, since: std::time::SystemTime) -> Vec<PreflightDiagnostic> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_FOUND: usize = 5;
    let deadline = Instant::now() + Duration::from_millis(500);
    let walk = ignore::WalkBuilder::new(root)
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .filter_entry(|e| !e.file_name().to_str().is_some_and(crate::files::is_skipped_dir))
        .build();
    let mut found = Vec::new();
    for entry in walk {
        if found.len() == MAX_FOUND || Instant::now() >= deadline {
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file())
            || !entry.path().extension().is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_BYTES || !meta.modified().is_ok_and(|t| t >= since) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Err(err) = serde_json::from_slice::<IgnoredAny>(&strip_jsonc(text)) {
            let path = entry.path().strip_prefix(root).unwrap_or(entry.path());
            found.push(PreflightDiagnostic {
                tier: 1,
                path: Some(path.to_string_lossy().replace('\\', "/")),
                line: Some(err.line()),
                message: format!("invalid JSON (changed while a shell command ran): {err}"),
            });
        }
    }
    found
}

/// Blank comments and trailing commas without joining adjacent tokens,
/// modifying quoted text, or moving diagnostic byte offsets/line numbers.
fn strip_jsonc(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let mut trailing_comma = None;
    let mut previous = None;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let Some(length) = text[i + 2..].find("*/") else {
                    // Leave the unclosed comment in place for serde's diagnostic.
                    break;
                };
                let end = i + 2 + length + 2;
                for byte in &mut out[i..end] {
                    if !matches!(*byte, b'\n' | b'\r') {
                        *byte = b' ';
                    }
                }
                i = end;
                continue;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'}' | b']' => {
                if let Some(index) = trailing_comma {
                    out[index] = b' ';
                }
            }
            _ => {}
        }
        trailing_comma = (b == b',' && !matches!(previous, None | Some(b'{' | b'[' | b','))).then_some(i);
        previous = Some(b);
        i += 1;
    }
    out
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum LexicalBalance {
    Clean,
    Uncertain,
    Error { line: usize, message: String },
}

/// Conservative lexical delimiter fallback when native tool is unavailable:
/// yields Uncertain (skipped) on any ambiguous construct (Rust raw strings/single-quote, JS template/regex).
fn check_delimiter_balance_conservative(src: &str, is_rust: bool) -> LexicalBalance {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        LineComment,
        BlockComment { depth: usize, start_line: usize },
        DoubleQuote { start_line: usize },
        SingleQuote { start_line: usize },
    }

    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut state = State::Normal;
    let mut stack: Vec<(u8, usize)> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
        }

        match state {
            State::Normal => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = State::LineComment;
                    i += 2;
                    continue;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = State::BlockComment { depth: 1, start_line: line };
                    i += 2;
                    continue;
                }
                if !is_rust && b == b'/' {
                    return LexicalBalance::Uncertain;
                }
                if is_rust && looks_like_rust_raw_string(bytes, i) {
                    return LexicalBalance::Uncertain;
                }
                if b == b'\'' {
                    if !is_rust {
                        state = State::SingleQuote { start_line: line };
                        i += 1;
                        continue;
                    }
                    return LexicalBalance::Uncertain;
                }
                if b == b'\x60' {
                    return LexicalBalance::Uncertain;
                }
                if b == b'"' {
                    state = State::DoubleQuote { start_line: line };
                    i += 1;
                    continue;
                }

                match b {
                    b'(' | b'[' | b'{' => stack.push((b, line)),
                    b')' | b']' | b'}' => {
                        let expected = match b {
                            b')' => b'(',
                            b']' => b'[',
                            _ => b'{',
                        };
                        match stack.pop() {
                            Some((open, _)) if open == expected => {}
                            Some((open, open_line)) => {
                                return LexicalBalance::Error {
                                    line,
                                    message: format!(
                                        "mismatched closing '{}' (expected match for '{}' from line {})",
                                        b as char, open as char, open_line
                                    ),
                                };
                            }
                            None => {
                                return LexicalBalance::Error {
                                    line,
                                    message: format!("unmatched closing delimiter '{}'", b as char),
                                };
                            }
                        }
                    }
                    _ => {}
                }
            }
            State::LineComment => {
                if b == b'\n' {
                    state = State::Normal;
                }
            }
            State::BlockComment { depth, start_line } => {
                if is_rust && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = State::BlockComment { depth: depth + 1, start_line };
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    if depth <= 1 {
                        state = State::Normal;
                    } else {
                        state = State::BlockComment { depth: depth - 1, start_line };
                    }
                    i += 2;
                    continue;
                }
            }
            State::DoubleQuote { .. } => {
                if b == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = State::Normal;
                }
            }
            State::SingleQuote { .. } => {
                if b == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = State::Normal;
                }
            }
        }
        i += 1;
    }

    match state {
        State::BlockComment { start_line, .. } => {
            LexicalBalance::Error { line: start_line, message: "unclosed block comment".to_owned() }
        }
        State::DoubleQuote { start_line } | State::SingleQuote { start_line } => {
            LexicalBalance::Error { line: start_line, message: "unclosed string literal".to_owned() }
        }
        State::Normal | State::LineComment => {
            if let Some((open, open_line)) = stack.pop() {
                LexicalBalance::Error {
                    line: open_line,
                    message: format!("unclosed opening delimiter '{}'", open as char),
                }
            } else {
                LexicalBalance::Clean
            }
        }
    }
}

fn looks_like_rust_raw_string(bytes: &[u8], idx: usize) -> bool {
    if idx > 0 {
        let prev = bytes[idx - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return false;
        }
    }
    let mut p = idx;
    if bytes[p] == b'b' || bytes[p] == b'c' {
        p += 1;
        if p >= bytes.len() {
            return false;
        }
    }
    if bytes[p] != b'r' {
        return false;
    }
    p += 1;
    while p < bytes.len() && bytes[p] == b'#' {
        p += 1;
    }
    p < bytes.len() && bytes[p] == b'"'
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_check_that_runs_out_of_time_ends_its_tool_and_its_thread() {
        /// A check that takes far longer than every limit, and says whether it began and whether it still runs.
        #[derive(Clone, Default)]
        struct SlowRunner {
            began: Arc<AtomicBool>,
            running: Arc<AtomicBool>,
        }
        impl SlowRunner {
            fn wait_until_idle(&self) -> bool {
                let deadline = Instant::now() + Duration::from_secs(15);
                while self.running.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                !self.running.load(Ordering::Acquire)
            }
        }
        impl SyntaxToolRunner for SlowRunner {
            fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome {
                struct Running(Arc<AtomicBool>);
                impl Drop for Running {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                self.running.store(true, Ordering::Release);
                let _running = Running(Arc::clone(&self.running));
                self.began.store(true, Ordering::Release);
                #[cfg(windows)]
                let cmd = {
                    let mut c = harness_process::command("ping");
                    c.args(["-n", "30", "127.0.0.1"]);
                    c
                };
                #[cfg(not(windows))]
                let cmd = {
                    let mut c = harness_process::command("sleep");
                    c.arg("30");
                    c
                };
                match run_command_until(cmd, None, check.deadline, check.cancel) {
                    CommandExecOutcome::TimedOut => SyntaxToolOutcome::Skipped,
                    _ => SyntaxToolOutcome::Passed,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("slow.rs");
        std::fs::write(&file, "pub fn ok() {}\n").unwrap();
        let touched =
            vec![TouchedFile { path_display: "slow.rs".into(), abs_path: file, operation: ChangeOperation::Create }];

        // On a busy machine the time can be up before the check begins, which proves nothing: then it gets more.
        for timeout in [Duration::from_millis(500), Duration::from_secs(5), Duration::from_secs(20)] {
            let runner = SlowRunner::default();
            let checker: Arc<dyn PreflightChecker> =
                Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(runner.clone())));
            let started = Instant::now();
            let outcome = run_preflight_gate(&checker, dir.path(), &touched, timeout, false, Duration::ZERO);
            assert_eq!(outcome.status, PreflightStatus::Skipped);
            assert!(started.elapsed() < timeout + Duration::from_secs(5), "timeout took {:?}", started.elapsed());
            if runner.began.load(Ordering::Acquire) {
                assert!(runner.wait_until_idle(), "the tool and its thread must end with the time of the check");
                return;
            }
        }
        panic!("the check never began");
    }

    #[test]
    fn tier2_parsers_and_opt_in_cargo_check_compile_preflight() {
        let cargo_out = "\
src\\lib.rs:3:12: warning: unused variable
src\\lib.rs:12:5: error[E0308]: mismatched types
C:\\proj\\src\\main.rs:8:1: error: expected `;`, found `}`
";
        let rust_diags = parse_cargo_short_diagnostics(cargo_out);
        assert_eq!(rust_diags.len(), 2);
        assert_eq!(rust_diags[0].tier, 2);
        assert_eq!(rust_diags[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(rust_diags[0].line, Some(12));
        assert!(rust_diags[0].message.contains("E0308"));
        assert_eq!(rust_diags[1].path.as_deref(), Some("C:/proj/src/main.rs"));
        assert_eq!(rust_diags[1].line, Some(8));

        let tsc_out = "\
src\\app.ts(14,7): error TS2322: Type 'string' is not assignable to type 'number'.
src/util.ts:22:3 - error TS2304: Cannot find name 'missing'.
";
        let ts_diags = parse_tsc_diagnostics(tsc_out);
        assert_eq!(ts_diags.len(), 2);
        assert_eq!(ts_diags[0].tier, 2);
        assert_eq!(ts_diags[0].path.as_deref(), Some("src/app.ts"));
        assert_eq!(ts_diags[0].line, Some(14));
        assert!(ts_diags[0].message.contains("TS2322"));
        assert_eq!(ts_diags[1].path.as_deref(), Some("src/util.ts"));
        assert_eq!(ts_diags[1].line, Some(22));
        assert!(ts_diags[1].message.contains("TS2304"));

        // End-to-end opt-in Tier 2 compile preflight on a minimal standalone Rust crate.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"tier2_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let lib_rs = dir.path().join("src/lib.rs");
        std::fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();
        let touched = vec![TouchedFile {
            path_display: "src/lib.rs".into(),
            abs_path: lib_rs.clone(),
            operation: ChangeOperation::Create,
        }];

        let checker = SyntaxPreflightChecker {
            compile: true,
            cargo_target_dir: Some(dir.path().join("target")),
            ..Default::default()
        };
        let checker: Arc<dyn PreflightChecker> = Arc::new(checker);
        assert!(checker.has_tier2());
        let gate = || {
            let limit = Duration::from_secs(30);
            run_preflight_gate(&checker, dir.path(), &touched, limit, true, limit)
        };
        let ok = gate();
        assert_eq!(ok.tier2_status, PreflightStatus::Passed, "{ok:?}");
        assert!(ok.allow_squash);

        // Introduce a real Rust type error (syntactically valid for Tier 1, caught by Tier 2 cargo check).
        std::fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    \"wrong\"\n}\n").unwrap();
        let fail = gate();
        assert_eq!(fail.tier2_status, PreflightStatus::Failed, "{fail:?}");
        assert_eq!(fail.status, PreflightStatus::Failed);
        assert!(!fail.allow_squash);
        assert!(fail.diagnostics.iter().any(|d| d.tier == 2 && d.message.contains("E0308")), "{:?}", fail.diagnostics);
    }

    #[test]
    fn the_checker_of_a_batch_compiles_only_if_the_batch_or_the_checker_asks_for_it() {
        let has_tier2 = |compile: bool, batch: bool| {
            let checker = SyntaxPreflightChecker { compile, ..Default::default() };
            assert_eq!(checker.has_tier2(), compile);
            checker.for_batch(FileResults::default(), batch).unwrap().has_tier2()
        };
        assert!(!has_tier2(false, false));
        assert!(has_tier2(false, true));
        assert!(has_tier2(true, false));
    }
}

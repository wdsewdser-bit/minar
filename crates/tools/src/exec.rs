//! Controlled h.bash process-tree execution, feature-gated exit-0 compression, and +-10-line error/stack extraction.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use harness_store::Store;
use harness_types::{BlobRef, HarnessFeatures, JobId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::files::resolve_workspace_path;
use crate::jobs::{CancelToken, JobKind, JobRegistry, JobState};
use crate::process_tree::{
    run_command_in_job, ProcessControlHooks, ProcessTreeRunConfig, ProcessTreeStatus, DEFAULT_CLEANUP_TIMEOUT,
    DEFAULT_MAX_CAPTURE_BYTES,
};
use crate::ToolsError;

pub mod keeper;

/// Default h.bash timeout (30 seconds).
pub(crate) const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(30);

/// Error context extraction radius (+-10 lines).
pub(crate) const DEFAULT_ERROR_CONTEXT_RADIUS: usize = 10;

/// The output of a successful command is shown whole up to this size. A model that misses a line of it runs the command
/// again, and that request costs far more than this text.
const WHOLE_OUTPUT_BYTES: usize = 4096;
/// What is shown of the beginning and of the end of a longer one.
const FOLDED_HEAD_BYTES: usize = 1024;
const FOLDED_TAIL_BYTES: usize = 2048;
/// Where a folded output says that the rest is.
pub(crate) const REST_OF_OUTPUT: &str = "stdout has the whole text";

/// Shell selector for h.bash and managed daemons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BashShell {
    /// Platform default (cmd.exe on Windows; bash -lc on Unix, or sh -c where there is no bash).
    #[default]
    #[cfg_attr(not(windows), serde(alias = "bash"))]
    Auto,
    /// Explicit Windows cmd.exe.
    #[serde(alias = "cmd.exe")]
    Cmd,
    /// Explicit Windows PowerShell.
    #[serde(alias = "powershell", alias = "powershell.exe", alias = "pwsh")]
    PowerShell,
    /// Explicit POSIX sh.
    #[cfg_attr(windows, serde(alias = "bash"))]
    Sh,
}

/// Execution options for h.bash.
#[derive(Clone, Debug, Default)]
pub struct BashOptions {
    /// Optional working directory confined to workspace_root.
    pub cwd: Option<String>,
    /// Optional timeout in milliseconds (must be >= 1).
    pub timeout_ms: Option<u64>,
    /// Optional explicit shell override.
    pub shell: BashShell,
    /// Opt in for verification pipelines only. Never change ordinary shell/daemon defaults.
    pub pipefail: bool,
    /// Optional cancellation token for preemptive process-tree kill.
    pub cancel: Option<CancelToken>,
    /// Override folding toggle.
    pub compress_override: Option<bool>,
    /// Max captured bytes per stream (default 4 MiB).
    pub max_capture_bytes: Option<usize>,
    /// Cleanup deadline after process kill or completion.
    pub cleanup_timeout: Option<Duration>,
    /// Injectable process-control hooks.
    pub hooks: ProcessControlHooks,
}

/// Terminal status of an h.bash execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

/// Single extracted error context window (+-10 lines with stack).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorSnippet {
    /// 1-based inclusive start line.
    pub start_line: usize,
    /// 1-based inclusive end line.
    pub end_line: usize,
    /// 1-based matched error/stack anchor lines.
    pub match_lines: Vec<usize>,
    /// Extracted context text slice.
    pub text: String,
}

/// Complete error context extraction report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorExtract {
    /// Merged human/model-readable error context.
    pub rendered: String,
    /// Disjoint merged context windows.
    pub snippets: Vec<ErrorSnippet>,
    /// Total lines in the inspected output.
    pub total_lines: usize,
    /// 1-based detected error lines.
    pub error_lines_detected: Vec<usize>,
}

/// Return payload of h.bash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<crate::receipt_facts::FileChangeFact>,
    pub job_id: JobId,
    pub status: ExecStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Says what `status` says. Kept, as `cancelled` is, for the pages and scripts that read this flag.
    pub timed_out: bool,
    pub cancelled: bool,
    pub compressed: bool,
    pub stdout: String,
    pub stderr: String,
    /// Final rendered output.
    pub output: String,
    pub stdout_lossy: bool,
    pub stderr_lossy: bool,
    /// Whether stdout exceeded max_capture_bytes and was truncated.
    #[serde(default)]
    pub stdout_truncated: bool,
    /// Whether stderr exceeded max_capture_bytes and was truncated.
    #[serde(default)]
    pub stderr_truncated: bool,
    /// Whether post-kill cleanup exceeded cleanup_timeout and moved to reaper.
    #[serde(default)]
    pub cleanup_incomplete: bool,
    /// Non-fatal warnings (Job fallback, truncation, incomplete cleanup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Not in the result that scripts and the model get: `output` is its text.
    #[serde(skip)]
    pub error_context: Option<ErrorExtract>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<BlobRef>,
    /// Blob ref to output metadata (truncated flags & warnings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_meta_ref: Option<BlobRef>,
    /// Opaque session-scoped evidence handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_handle: Option<String>,
    /// Short evidence_slice call hint on failure paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hint: Option<String>,
}

/// Validate and resolve cwd inside workspace_root.
pub(crate) fn resolve_workspace_cwd(workspace_root: &Path, cwd: Option<&str>) -> Result<PathBuf, ToolsError> {
    let target = match cwd {
        Some(raw) => {
            if raw.trim().is_empty() {
                return Err(ToolsError::InvalidArgument("cwd must not be empty when provided".to_owned()));
            }
            let wp = resolve_workspace_path(workspace_root, raw)?;
            wp.abs
        }
        None => resolve_workspace_path(workspace_root, ".")?.abs,
    };

    if !target.exists() {
        return Err(ToolsError::NotFound { path: target.display().to_string() });
    }
    if !target.is_dir() {
        return Err(ToolsError::InvalidArgument(format!("cwd is not a directory: {}", target.display())));
    }
    Ok(target)
}

/// Alpine and other small systems come without bash.
fn has_bash(path: Option<&OsStr>) -> bool {
    path.is_none_or(|path| std::env::split_paths(path).any(|dir| dir.join("bash").is_file()))
}

/// Build a shell Command for Windows/Unix.
pub(crate) fn build_shell_command(cmd_str: &str, cwd: &Path, shell: BashShell) -> Result<Command, ToolsError> {
    shell_command(cmd_str, cwd, shell, false)
}

fn shell_command(cmd_str: &str, cwd: &Path, shell: BashShell, pipefail: bool) -> Result<Command, ToolsError> {
    if pipefail && (cfg!(windows) || shell != BashShell::Auto) {
        return Err(ToolsError::InvalidArgument(
            "pipefail requires the default Unix Bash shell; otherwise run the check directly and inspect exit_code"
                .into(),
        ));
    }
    if cmd_str.trim().is_empty() {
        return Err(ToolsError::InvalidArgument("command must not be empty".to_owned()));
    }
    if cmd_str.contains('\0') {
        return Err(ToolsError::InvalidArgument("command must not contain NUL bytes".to_owned()));
    }

    let resolved = match shell {
        BashShell::Auto if cfg!(windows) => BashShell::Cmd,
        BashShell::Auto if !pipefail && !has_bash(std::env::var_os("PATH").as_deref()) => BashShell::Sh,
        other => other,
    };

    let mut command = match resolved {
        BashShell::Cmd => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                if cmd_str.contains('\n') || cmd_str.contains('\r') {
                    return Err(ToolsError::InvalidArgument(
                        "cmd.exe single-line command cannot contain raw newlines; use PowerShell shell or && chaining"
                            .to_owned(),
                    ));
                }
                let mut c = harness_process::command("cmd.exe");
                c.raw_arg(cmd_raw_arg(cmd_str));
                c
            }
            #[cfg(not(windows))]
            {
                let _ = cmd_str;
                return Err(ToolsError::InvalidArgument("cmd.exe shell is only available on Windows".to_owned()));
            }
        }
        BashShell::PowerShell => {
            let mut c = harness_process::command(if cfg!(windows) { "powershell.exe" } else { "pwsh" });
            // PowerShell ends with 1 for any failure of the last command: pass on the code of the program instead.
            // Get-Variable, because under strict mode reading a variable that was never set is an error of its own.
            let script = format!(
                "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding; {cmd_str}
if (-not $?) {{ $code = Get-Variable LASTEXITCODE -ValueOnly -ErrorAction Ignore; if ($code) {{ exit $code }}; exit 1 }}"
            );
            c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            if let Some(inherited) = std::env::var_os("PSModulePath").filter(|_| cfg!(windows)) {
                c.env("PSModulePath", without_powershell_7(&inherited));
            }
            c
        }
        BashShell::Auto => {
            let mut c = harness_process::command("bash");
            if pipefail {
                c.args(["-o", "pipefail"]);
            }
            c.args(["-lc", cmd_str]);
            c
        }
        BashShell::Sh => {
            let mut c = harness_process::command("sh");
            c.args(["-c", cmd_str]);
            c
        }
    };

    // Pipes have no console encoding negotiation; make common child runtimes emit UTF-8.
    command.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    command.current_dir(cwd);
    Ok(command)
}

/// The folders where Windows PowerShell looks for its modules. PowerShell 7 puts its own folder in front, and every
/// program started from it, like Minar, hands that on. Windows PowerShell cannot load what it finds there, and then has
/// no Get-FileHash, New-Guid or Get-Acl.
fn without_powershell_7(module_path: &OsStr) -> OsString {
    let folders = std::env::split_paths(module_path).filter(|folder| !folder.with_file_name("pwsh.dll").is_file());
    std::env::join_paths(folders).unwrap_or_else(|_| module_path.to_owned())
}

#[cfg(windows)]
fn cmd_raw_arg(cmd: &str) -> String {
    format!("/D /S /C \"chcp 65001 >nul & {cmd}\"")
}

/// The output of a successful command, and whether it is so long that only its beginning and its end are left.
pub(crate) fn fold_exit_zero_output(text: &str) -> (String, bool) {
    if text.len() <= WHOLE_OUTPUT_BYTES {
        return (text.to_owned(), false);
    }
    // Whole lines, unless one line alone is longer than that.
    let near = &text[..text.floor_char_boundary(FOLDED_HEAD_BYTES)];
    let head = near.rfind('\n').map_or(near, |end| &near[..=end]);
    let near = &text[text.ceil_char_boundary(text.len() - FOLDED_TAIL_BYTES)..];
    let tail = near.trim_end().find('\n').map_or(near, |end| &near[end + 1..]);
    let left_out = &text[head.len()..text.len() - tail.len()];
    let line_end = if head.ends_with('\n') { "" } else { "\n" };
    let note = format!(
        "[exit 0: {} of {} lines ({} of {} bytes) are left out here; {REST_OF_OUTPUT}]",
        left_out.lines().count(),
        text.lines().count(),
        left_out.len(),
        text.len(),
    );
    (format!("{head}{line_end}{note}\n{tail}"), true)
}

fn is_error_anchor(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let trimmed = lower.trim_start();
    trimmed.starts_with("error:")
        || trimmed.starts_with("error[")
        || trimmed.starts_with("fatal:")
        || trimmed.starts_with("panic:")
        || trimmed.starts_with("traceback (most recent call last)")
        || trimmed.starts_with("unhandled")
        || trimmed.starts_with("uncaught")
        || trimmed.contains("panicked at")
        || trimmed.contains("stack backtrace:")
        || trimmed.contains("syntaxerror:")
        || trimmed.contains("typeerror:")
        || trimmed.contains("referenceerror:")
        || trimmed.contains("rangeerror:")
        || trimmed.contains("exception:")
        || trimmed.contains("error:")
        || trimmed.contains("segmentation fault")
        || trimmed.contains("not recognized as an internal or external command")
        || trimmed.contains("failed:")
        || trimmed.contains("test result: failed")
        || (trimmed.contains("error") && trimmed.contains("-->"))
}

fn is_stack_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    // JS/Node/C#/Java/Rust backtrace frames: "at ...", "0: ...", "File "...", line ..."
    if trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed.starts_with("--> ")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("note: run with")
    {
        return true;
    }
    // Rust numbered backtrace line like "   0: std::panicking::..." or "  12: ..."
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        if !prefix.is_empty()
            && prefix.len() <= 4
            && prefix.bytes().all(|b| b.is_ascii_digit())
            && rest.starts_with(' ')
        {
            return true;
        }
    }
    false
}

/// Extract +-radius lines (default +-10) around each error/stack line, preserving stack traces and merging overlaps.
pub(crate) fn extract_error_context(text: &str, radius: usize) -> ErrorExtract {
    if text.is_empty() {
        return ErrorExtract {
            rendered: String::new(),
            snippets: Vec::new(),
            total_lines: 0,
            error_lines_detected: Vec::new(),
        };
    }

    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let mut error_lines_detected = Vec::new();
    let mut raw_windows: Vec<(usize, usize, Vec<usize>)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let anchor = is_error_anchor(line);
        let stack = is_stack_frame(line);
        if anchor || stack {
            let line_no = idx + 1;
            if anchor {
                error_lines_detected.push(line_no);
            }
            let start = idx.saturating_sub(radius);
            let end = (idx + radius + 1).min(total_lines); // exclusive
            raw_windows.push((start, end, vec![line_no]));
        }
    }

    if raw_windows.is_empty() {
        let start = total_lines.saturating_sub(radius * 2 + 1);
        let end = total_lines;
        raw_windows.push((start, end, Vec::new()));
    }

    // Merge overlapping or adjacent windows.
    let mut merged: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for (s, e, matches) in raw_windows {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                last.2.extend(matches);
                continue;
            }
        }
        merged.push((s, e, matches));
    }

    let mut snippets = Vec::with_capacity(merged.len());
    let mut rendered_parts = Vec::new();
    let mut prev_end = 0usize;

    for (s, e, matches) in merged {
        if s > prev_end {
            rendered_parts.push(format!("... [omitted {} lines] ...", s - prev_end));
        }
        let snippet_text = lines[s..e].join("\n");
        rendered_parts.push(snippet_text.clone());
        snippets.push(ErrorSnippet { start_line: s + 1, end_line: e, match_lines: matches, text: snippet_text });
        prev_end = e;
    }

    if prev_end < total_lines {
        rendered_parts.push(format!("... [omitted {} lines] ...", total_lines - prev_end));
    }

    ErrorExtract { rendered: rendered_parts.join("\n"), snippets, total_lines, error_lines_detected }
}

pub(crate) fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.trim_end_matches(&['\r', '\n'][..]), stderr.trim_end_matches(&['\r', '\n'][..])) {
        ("", "") => String::new(),
        (out, "") => out.to_owned(),
        ("", err) => err.to_owned(),
        (out, err) => format!("{out}\n{err}"),
    }
}
pub fn execute_bash(
    workspace_root: &Path,
    cmd_str: &str,
    opts: BashOptions,
    features: &HarnessFeatures,
    jobs: &JobRegistry,
    store: Option<&Store>,
) -> Result<BashResult, ToolsError> {
    if opts.timeout_ms == Some(0) {
        return Err(ToolsError::InvalidArgument("timeout_ms must be >= 1".to_owned()));
    }
    let cwd = resolve_workspace_cwd(workspace_root, opts.cwd.as_deref())?;
    let command = shell_command(cmd_str, &cwd, opts.shell, opts.pipefail)?;

    let timeout = opts.timeout_ms.map(Duration::from_millis).unwrap_or(DEFAULT_BASH_TIMEOUT);
    let cancel = opts.cancel.clone().unwrap_or_default();
    let max_capture_bytes = opts.max_capture_bytes.unwrap_or(DEFAULT_MAX_CAPTURE_BYTES);

    let owns_job = cancel.managed_bash.is_none();
    let job_id = cancel
        .managed_bash
        .clone()
        .unwrap_or_else(|| jobs.register_foreground_job(JobKind::Exec, cmd_str, cancel.clone()));
    let job_id_for_pid = job_id.clone();
    let on_pid = move |pid: u32| {
        jobs.set_pid(&job_id_for_pid, pid);
    };

    let cleanup_timeout = opts.cleanup_timeout.unwrap_or(DEFAULT_CLEANUP_TIMEOUT);
    let outcome = if let Some(host) = cancel.managed_bash.as_ref().and_then(|id| jobs.keeper_for_bash(id)) {
        keeper::capture(command, cmd_str, &job_id, &opts, features, jobs, host.as_ref(), &cancel, timeout)
    } else {
        run_command_in_job(
            command,
            ProcessTreeRunConfig {
                timeout,
                deadline: None,
                cleanup_timeout,
                max_capture_bytes,
                stdin_bytes: None,
                hooks: opts.hooks.clone(),
                background: jobs.background_owner(),
            },
            &cancel,
            Some(&on_pid),
        )
        .map_err(ToolsError::Io)
    }
    .inspect_err(|err| {
        if owns_job {
            jobs.finish_job(
                &job_id,
                JobState::Failed,
                None,
                Vec::new(),
                Some(json!({ "spawn_error": err.to_string() })),
            );
        }
    })?;
    Ok(render_bash(outcome, opts, features, jobs, store, job_id, owns_job))
}

fn render_bash(
    outcome: crate::process_tree::ProcessTreeOutcome,
    opts: BashOptions,
    features: &HarnessFeatures,
    jobs: &JobRegistry,
    store: Option<&Store>,
    job_id: JobId,
    owns_job: bool,
) -> BashResult {
    let max_capture_bytes = opts.max_capture_bytes.unwrap_or(DEFAULT_MAX_CAPTURE_BYTES);
    let status = match outcome.status {
        ProcessTreeStatus::Completed => {
            if outcome.exit_code == Some(0) {
                ExecStatus::Succeeded
            } else {
                ExecStatus::Failed
            }
        }
        ProcessTreeStatus::TimedOut => ExecStatus::TimedOut,
        ProcessTreeStatus::Cancelled => ExecStatus::Cancelled,
    };
    let timed_out = status == ExecStatus::TimedOut;
    let cancelled = status == ExecStatus::Cancelled;

    let mut warnings = outcome.warnings.clone();
    if outcome.stdout_truncated || outcome.stderr_truncated {
        warnings.push(format!(
            "output truncated at max_capture_bytes={max_capture_bytes} (stdout_truncated={}, stderr_truncated={})",
            outcome.stdout_truncated, outcome.stderr_truncated
        ));
    }

    let combined = combine_streams(&outcome.stdout.text, &outcome.stderr.text);
    let mut output_ref = None;
    let mut output_meta_ref = None;
    if let Some(st) = store {
        if !combined.is_empty() {
            if let Ok(blob) = st.put_blob(combined.as_bytes(), "text/plain; charset=utf-8") {
                output_ref = Some(blob);
            }
        }
        // Only an output that is not the whole truth needs an explanation beside it.
        let incomplete =
            !warnings.is_empty() || outcome.stdout.lossy || outcome.stderr.lossy || outcome.cleanup_incomplete;
        if incomplete {
            let meta = json!({
                "job_id": job_id.as_str(),
                "output_ref": output_ref,
                "max_capture_bytes": max_capture_bytes,
                "stdout_truncated": outcome.stdout_truncated,
                "stderr_truncated": outcome.stderr_truncated,
                "stdout_lossy": outcome.stdout.lossy,
                "stderr_lossy": outcome.stderr.lossy,
                "cleanup_incomplete": outcome.cleanup_incomplete,
                "warnings": warnings,
            });
            output_meta_ref = st.put_blob(meta.to_string().as_bytes(), "application/json").ok();
        }
    }

    let compress_enabled = opts.compress_override.unwrap_or(features.enable_bash_compress);

    let (mut output, compressed, error_context) = match status {
        ExecStatus::Succeeded => {
            if compress_enabled {
                let (folded, did_fold) = fold_exit_zero_output(&combined);
                (folded, did_fold, None)
            } else {
                (combined, false, None)
            }
        }
        ExecStatus::Failed | ExecStatus::TimedOut | ExecStatus::Cancelled => {
            let extract = extract_error_context(&combined, DEFAULT_ERROR_CONTEXT_RADIUS);
            let rendered = if extract.rendered.is_empty() {
                match status {
                    ExecStatus::TimedOut => {
                        format!("[bash timed out after {} ms with no captured output]", outcome.duration_ms)
                    }
                    ExecStatus::Cancelled => "[bash cancelled with no captured output]".to_owned(),
                    ExecStatus::Failed => match outcome.exit_code {
                        Some(code) => format!("[bash exited with code {code} and no captured output]"),
                        None => "[bash ended with no captured output]".to_owned(),
                    },
                    ExecStatus::Succeeded => unreachable!(),
                }
            } else {
                extract.rendered.clone()
            };
            (rendered, false, Some(extract))
        }
    };

    if !warnings.is_empty() {
        let notice = warnings.iter().map(|w| format!("[warning: {w}]")).collect::<Vec<_>>().join("\n");
        output = if output.is_empty() { notice } else { format!("{output}\n{notice}") };
    }

    let job_state = match status {
        ExecStatus::Succeeded => JobState::Succeeded,
        ExecStatus::Failed => JobState::Failed,
        ExecStatus::TimedOut => JobState::TimedOut,
        ExecStatus::Cancelled => JobState::Cancelled,
    };
    let job_err = if job_state == JobState::Succeeded {
        None
    } else {
        Some(json!({
            "status": status,
            "exit_code": outcome.exit_code,
            "timed_out": timed_out,
            "cancelled": cancelled,
            "stdout_truncated": outcome.stdout_truncated,
            "stderr_truncated": outcome.stderr_truncated,
            "cleanup_incomplete": outcome.cleanup_incomplete,
            "warnings": warnings,
        }))
    };
    let mut refs = Vec::new();
    if let Some(r) = &output_ref {
        refs.push(r.clone());
    }
    if let Some(m) = &output_meta_ref {
        refs.push(m.clone());
    }
    if owns_job {
        jobs.finish_job(&job_id, job_state, outcome.exit_code, refs, job_err);
    }

    BashResult {
        file_changes: Vec::new(),
        job_id,
        status,
        exit_code: outcome.exit_code,
        timed_out,
        cancelled,
        compressed,
        stdout: outcome.stdout.text,
        stderr: outcome.stderr.text,
        output,
        stdout_lossy: outcome.stdout.lossy,
        stderr_lossy: outcome.stderr.lossy,
        stdout_truncated: outcome.stdout_truncated,
        stderr_truncated: outcome.stderr_truncated,
        cleanup_incomplete: outcome.cleanup_incomplete,
        warnings,
        error_context,
        duration_ms: outcome.duration_ms,
        output_ref,
        output_meta_ref,
        evidence_handle: None,
        evidence_hint: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(range: std::ops::RangeInclusive<usize>) -> String {
        range.map(|n| format!("line-{n}\n")).collect()
    }

    #[test]
    fn only_a_long_output_of_a_successful_command_is_folded_to_its_beginning_and_end() {
        let whole = "x".repeat(WHOLE_OUTPUT_BYTES);
        assert_eq!(fold_exit_zero_output(&whole), (whole.clone(), false));

        let text = lines(1..=1000);
        let note = "[exit 0: 648 of 1000 lines (5832 of 8893 bytes) are left out here; stdout has the whole text]\n";
        let (folded, did_fold) = fold_exit_zero_output(&text);
        assert!(did_fold);
        let (head, tail) = folded.split_once(note).unwrap_or_else(|| panic!("{folded}"));
        assert!(text.starts_with(head) && head.ends_with('\n') && head.len() <= FOLDED_HEAD_BYTES, "{head}");
        assert!(text.ends_with(tail) && tail.starts_with("line-") && tail.len() <= FOLDED_TAIL_BYTES, "{tail}");

        // One long line has no other place to cut than between two characters.
        let line = "验".repeat(2000);
        let (folded, _) = fold_exit_zero_output(&line);
        let (head, tail) = folded.split_once("\n[exit 0: 1 of 1 lines (").unwrap();
        assert_eq!((head, tail.lines().last().unwrap()), ("验".repeat(341).as_str(), "验".repeat(682).as_str()));
    }

    #[test]
    fn a_failure_shows_the_error_with_its_stack_and_ten_lines_around_it() {
        let error = "TypeError: boom at runtime\n    at stepOne (app.js:10:5)\n    at main (app.js:22:3)\n";
        let text = lines(1..=30) + error + &lines(41..=70);
        let shown = extract_error_context(&text, DEFAULT_ERROR_CONTEXT_RADIUS);
        let around = lines(21..=30) + error + &lines(41..=50);
        assert_eq!(shown.rendered, format!("... [omitted 20 lines] ...\n{around}... [omitted 20 lines] ..."));
        assert_eq!((shown.snippets.len(), shown.error_lines_detected), (1, vec![31]));
    }

    #[test]
    fn the_lines_of_a_failure_are_shown_with_their_places() {
        let five_digits_are_no_frame = "12345: x";
        for (text, rendered, places, errors) in [
            (
                format!("a\nerror: one\nb\nerror: two\nc\nd\n{five_digits_are_no_frame}\ne\n   7: std::main\nf\n"),
                "a\nerror: one\nb\nerror: two\nc\n... [omitted 2 lines] ...\ne\n   7: std::main\nf",
                vec![(1, 5, vec![2, 4]), (8, 10, vec![9])],
                vec![2, 4],
            ),
            // Without an error its end says the most.
            (lines(1..=5), "... [omitted 2 lines] ...\nline-3\nline-4\nline-5", vec![(3, 5, vec![])], vec![]),
        ] {
            let shown = extract_error_context(&text, 1);
            assert_eq!((shown.rendered.as_str(), shown.error_lines_detected), (rendered, errors));
            let found: Vec<_> =
                shown.snippets.iter().map(|part| (part.start_line, part.end_line, part.match_lines.clone())).collect();
            assert_eq!(found, places);
        }
    }

    #[test]
    fn a_shell_goes_by_its_usual_names() {
        let shell = |name: &str| serde_json::from_value::<BashShell>(json!(name)).unwrap();
        assert_eq!(shell("cmd.exe"), BashShell::Cmd);
        for name in ["power_shell", "powershell", "powershell.exe", "pwsh"] {
            assert_eq!(shell(name), BashShell::PowerShell, "{name}");
        }
        assert_eq!(shell("bash"), if cfg!(windows) { BashShell::Sh } else { BashShell::Auto });
    }

    #[test]
    fn bash_counts_as_there_only_if_the_path_has_it() {
        let (with, without) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(with.path().join("bash"), "").unwrap();
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();
        assert!(has_bash(Some(&path(&[without.path(), with.path()]))));
        assert!(!has_bash(Some(&path(&[without.path()]))));
        assert!(has_bash(None), "without a PATH the system looks in its own places");
    }

    #[test]
    fn windows_powershell_does_not_look_into_the_modules_of_powershell_7() {
        let dir = tempfile::tempdir().unwrap();
        let folder = |name: &str| dir.path().join(name).join("Modules");
        std::fs::create_dir(dir.path().join("7")).unwrap();
        std::fs::write(dir.path().join("7/pwsh.dll"), "").unwrap();
        let path = |names: &[&str]| std::env::join_paths(names.iter().map(|name| folder(name))).unwrap();
        assert_eq!(without_powershell_7(&path(&["user", "7", "system"])), path(&["user", "system"]));
    }
}

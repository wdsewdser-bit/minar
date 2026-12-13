//! h.bash 受控进程树执行、exit 0 按特性开关折叠与报错前后 10 行（含栈）提取（W10）。
//! Controlled h.bash process-tree execution, feature-gated exit-0 compression, and +-10-line error/stack extraction (W10).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use harness_store::Store;
use harness_types::{BlobRef, HarnessFeatures, JobId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::files::resolve_workspace_path;
use crate::jobs::{CancelToken, JobKind, JobRegistry, JobState};
use crate::windows_process::{
    run_command_in_job, ProcessControlHooks, ProcessTreeRunConfig, ProcessTreeStatus,
    DEFAULT_CLEANUP_TIMEOUT, DEFAULT_MAX_CAPTURE_BYTES,
};
use crate::ToolsError;

pub mod keeper;

/// 默认 h.bash 命令超时（30 秒）/ Default h.bash timeout (30 seconds).
pub const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(30);

/// 报错上下文提取半径（错误前后各 10 行）/ Error context extraction radius (+-10 lines).
pub const DEFAULT_ERROR_CONTEXT_RADIUS: usize = 10;

/// exit 0 自动折叠阈值配置 / Threshold configuration for silent exit-0 output folding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashCompressConfig {
    /// 超过该行数时触发折叠 / Fold when line count exceeds this threshold.
    pub min_lines: usize,
    /// 超过该字节数时触发折叠 / Fold when byte count exceeds this threshold.
    pub min_bytes: usize,
    /// 折叠后保留末尾行数 / Number of trailing lines kept in the compressed summary.
    pub tail_lines: usize,
}

impl Default for BashCompressConfig {
    fn default() -> Self {
        Self {
            min_lines: 6,
            min_bytes: 512,
            tail_lines: 3,
        }
    }
}

/// 命令解释器选择 / Shell selector for h.bash and managed daemons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BashShell {
    /// 自动按平台选择（Windows 用 cmd.exe，非 Windows 用 bash -lc）/ Platform default (cmd.exe on Windows, bash -lc on Unix).
    #[default]
    Auto,
    /// 显式使用 Windows cmd.exe / Explicit Windows cmd.exe.
    Cmd,
    /// 显式使用 Windows PowerShell / Explicit Windows PowerShell.
    PowerShell,
    /// 显式使用 POSIX sh / Explicit POSIX sh.
    Sh,
}

/// h.bash 执行参数 / Execution options for h.bash.
#[derive(Clone, Debug, Default)]
pub struct BashOptions {
    /// 相对或工作区内绝对工作目录 / Optional working directory confined to workspace_root.
    pub cwd: Option<String>,
    /// 超时毫秒数（必须 >= 1）/ Optional timeout in milliseconds (must be >= 1).
    pub timeout_ms: Option<u64>,
    /// 显式指定 shell / Optional explicit shell override.
    pub shell: BashShell,
    /// Opt in for verification pipelines only. Never change ordinary shell/daemon defaults.
    pub pipefail: bool,
    /// 可选取消令牌 / Optional cancellation token for preemptive process-tree kill.
    pub cancel: Option<CancelToken>,
    /// 显式覆盖是否启用 exit 0 折叠（None 时遵循 HarnessFeatures::enable_bash_compress）/ Override folding toggle.
    pub compress_override: Option<bool>,
    /// 自定义折叠阈值配置 / Custom compression threshold config.
    pub compress_config: Option<BashCompressConfig>,
    /// 单流最大捕获字节数 / Max captured bytes per stream (default 4 MiB).
    pub max_capture_bytes: Option<usize>,
    /// 清理阶段最大等待超时（None 时默认 1500ms）/ Cleanup deadline after process kill or completion.
    pub cleanup_timeout: Option<Duration>,
    /// 可注入的进程控制钩子（用于测试 Job 降级、Resume 失败注入等）/ Injectable process-control hooks.
    pub hooks: ProcessControlHooks,
}

/// 命令执行结果状态 / Terminal status of an h.bash execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

/// 提取出的单段报错上下文（前后 10 行含栈）/ Single extracted error context window (+-10 lines with stack).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorSnippet {
    /// 起始行号（1-based）/ 1-based inclusive start line.
    pub start_line: usize,
    /// 结束行号（1-based）/ 1-based inclusive end line.
    pub end_line: usize,
    /// 命中的错误/栈特征行号（1-based）/ 1-based matched error/stack anchor lines.
    pub match_lines: Vec<usize>,
    /// 截取出的原始上下文文本 / Extracted context text slice.
    pub text: String,
}

/// 报错上下文提取完整结果 / Complete error context extraction report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorExtract {
    /// 合并后的可读错误上下文 / Merged human/model-readable error context.
    pub rendered: String,
    /// 各个不重叠窗口片段 / Disjoint merged context windows.
    pub snippets: Vec<ErrorSnippet>,
    /// 原始总行数 / Total lines in the inspected output.
    pub total_lines: usize,
    /// 命中的错误特征行号列表（1-based）/ 1-based detected error lines.
    pub error_lines_detected: Vec<usize>,
}

/// h.bash 返回结构 / Return payload of h.bash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<crate::receipt_facts::FileChangeFact>,
    pub job_id: JobId,
    pub status: ExecStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub compressed: bool,
    pub stdout: String,
    pub stderr: String,
    /// 送给模型阅读的最终输出（exit 0 时按开关折叠，报错时为前后 10 行含栈提取）/ Final rendered output.
    pub output: String,
    pub stdout_lossy: bool,
    pub stderr_lossy: bool,
    /// stdout 是否在 max_capture_bytes 处被截断 / Whether stdout exceeded max_capture_bytes and was truncated.
    #[serde(default)]
    pub stdout_truncated: bool,
    /// stderr 是否在 max_capture_bytes 处被截断 / Whether stderr exceeded max_capture_bytes and was truncated.
    #[serde(default)]
    pub stderr_truncated: bool,
    /// 进程树/管道清理是否超时未完全收尾 / Whether post-kill cleanup exceeded cleanup_timeout and moved to reaper.
    #[serde(default)]
    pub cleanup_incomplete: bool,
    /// 非致命运行时告警（Job 降级、输出截断、清理超时）/ Non-fatal warnings (Job fallback, truncation, incomplete cleanup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip)]
    pub raw_stdout: Vec<u8>,
    #[serde(skip)]
    pub raw_stderr: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_context: Option<ErrorExtract>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<BlobRef>,
    /// 存储中记录截断标记与告警的 JSON 元数据引用 / Blob ref to output metadata (truncated flags & warnings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_meta_ref: Option<BlobRef>,
    /// 会话作用域的不透明证据句柄（由网关按会话账本签发）/ Opaque session-scoped evidence handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_handle: Option<String>,
    /// 失败路径附带的简短 evidence_slice 调用提示 / Short evidence_slice call hint on failure paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hint: Option<String>,
}

/// 校验并将 cwd 解析为工作区内存在的目录 / Validate and resolve cwd inside workspace_root.
pub(crate) fn resolve_workspace_cwd(
    workspace_root: &Path,
    cwd: Option<&str>,
) -> Result<PathBuf, ToolsError> {
    let target = match cwd {
        Some(raw) => {
            if raw.trim().is_empty() {
                return Err(ToolsError::InvalidArgument(
                    "cwd must not be empty when provided".to_owned(),
                ));
            }
            let wp = resolve_workspace_path(workspace_root, raw)?;
            wp.abs
        }
        None => resolve_workspace_path(workspace_root, ".")?.abs,
    };

    if !target.exists() {
        return Err(ToolsError::NotFound {
            path: target.display().to_string(),
        });
    }
    if !target.is_dir() {
        return Err(ToolsError::InvalidArgument(format!(
            "cwd is not a directory: {}",
            target.display()
        )));
    }
    Ok(target)
}

/// 构造受控子进程 Command（共用于 h.bash 与 daemon_start）/ Build a shell Command for Windows/Unix.
pub(crate) fn build_shell_command(
    cmd_str: &str,
    cwd: &Path,
    shell: BashShell,
) -> Result<Command, ToolsError> {
    shell_command(cmd_str, cwd, shell, false)
}

fn shell_command(
    cmd_str: &str,
    cwd: &Path,
    shell: BashShell,
    pipefail: bool,
) -> Result<Command, ToolsError> {
    if pipefail && (cfg!(windows) || shell != BashShell::Auto) {
        return Err(ToolsError::InvalidArgument(
            "pipefail requires the default Unix Bash shell; otherwise run the check directly and inspect exit_code".into(),
        ));
    }
    if cmd_str.trim().is_empty() {
        return Err(ToolsError::InvalidArgument(
            "command must not be empty".to_owned(),
        ));
    }
    if cmd_str.contains('\0') {
        return Err(ToolsError::InvalidArgument(
            "command must not contain NUL bytes".to_owned(),
        ));
    }

    let resolved = match shell {
        BashShell::Auto if cfg!(windows) => BashShell::Cmd,
        other => other,
    };

    let mut command = match resolved {
        BashShell::Cmd => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                if cmd_str.contains('\n') || cmd_str.contains('\r') {
                    return Err(ToolsError::InvalidArgument(
                        "cmd.exe single-line command cannot contain raw newlines; use PowerShell shell or && chaining".to_owned(),
                    ));
                }
                let mut c = harness_process::command("cmd.exe");
                c.raw_arg(cmd_raw_arg(cmd_str));
                c
            }
            #[cfg(not(windows))]
            {
                let _ = cmd_str;
                return Err(ToolsError::InvalidArgument(
                    "cmd.exe shell is only available on Windows".to_owned(),
                ));
            }
        }
        BashShell::PowerShell => {
            let mut c = harness_process::command(if cfg!(windows) {
                "powershell.exe"
            } else {
                "pwsh"
            });
            let script = format!("[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding; {cmd_str}");
            c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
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

#[cfg(windows)]
fn cmd_raw_arg(cmd: &str) -> String {
    format!("/D /S /C \"chcp 65001 >nul & {cmd}\"")
}

/// 按特性开关与阈值对 exit 0 清洁输出执行静默折叠 / Fold clean exit-0 output when enabled and above threshold.
pub fn fold_exit_zero_output(text: &str, config: &BashCompressConfig) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let total_bytes = text.len();
    if total_lines <= config.min_lines && total_bytes <= config.min_bytes {
        return (text.to_owned(), false);
    }

    let keep = config.tail_lines.min(total_lines);
    let omitted_lines = total_lines.saturating_sub(keep);
    let tail_slice = if keep > 0 {
        lines[total_lines - keep..].join("\n")
    } else {
        String::new()
    };

    let summary = if tail_slice.is_empty() {
        format!("[bash exit 0 compressed: {total_lines} lines ({total_bytes} bytes) omitted]")
    } else {
        format!(
            "[bash exit 0 compressed: {omitted_lines}/{total_lines} lines ({total_bytes} bytes) omitted; tail {keep} lines]\n{tail_slice}"
        )
    };
    (summary, true)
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

/// 在报错输出中提取每个错误/栈特征行前后 radius 行（默认前后 10 行，含栈帧），合并重叠窗口。
/// Extract +-radius lines (default +-10) around each error/stack line, preserving stack traces and merging overlaps.
pub fn extract_error_context(text: &str, radius: usize) -> ErrorExtract {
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

    // 合并重叠或相邻窗口 / Merge overlapping or adjacent windows.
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

    for (s, e, mut matches) in merged {
        matches.sort_unstable();
        matches.dedup();
        if s > prev_end {
            rendered_parts.push(format!("... [omitted {} lines] ...", s - prev_end));
        }
        let snippet_text = lines[s..e].join("\n");
        rendered_parts.push(snippet_text.clone());
        snippets.push(ErrorSnippet {
            start_line: s + 1,
            end_line: e,
            match_lines: matches,
            text: snippet_text,
        });
        prev_end = e;
    }

    if prev_end < total_lines {
        rendered_parts.push(format!("... [omitted {} lines] ...", total_lines - prev_end));
    }

    ErrorExtract {
        rendered: rendered_parts.join("\n"),
        snippets,
        total_lines,
        error_lines_detected,
    }
}

pub(crate) fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (
        stdout.trim_end_matches(&['\r', '\n'][..]),
        stderr.trim_end_matches(&['\r', '\n'][..]),
    ) {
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
        return Err(ToolsError::InvalidArgument(
            "timeout_ms must be >= 1".to_owned(),
        ));
    }
    let cwd = resolve_workspace_cwd(workspace_root, opts.cwd.as_deref())?;
    let command = shell_command(cmd_str, &cwd, opts.shell, opts.pipefail)?;

    let timeout = opts
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_BASH_TIMEOUT);
    let cancel = opts.cancel.clone().unwrap_or_default();
    let max_capture_bytes = opts.max_capture_bytes.unwrap_or(DEFAULT_MAX_CAPTURE_BYTES);

    let owns_job = cancel.managed_bash.is_none();
    let job_id = cancel.managed_bash.clone().unwrap_or_else(|| jobs.register_foreground_job(JobKind::Exec, cmd_str, cancel.clone()));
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
        ).map_err(ToolsError::Io)
    }
    .map_err(|err| {
        if owns_job {
            jobs.finish_job(
                &job_id,
                JobState::Failed,
                None,
                Vec::new(),
                Some(json!({ "spawn_error": err.to_string() })),
            );
        }
        err
    })?;
    Ok(render_bash(outcome, opts, features, jobs, store, job_id, owns_job))
}

fn render_bash(
    outcome: crate::windows_process::ProcessTreeOutcome,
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
        if let Ok(meta_bytes) = serde_json::to_vec(&meta) {
            if let Ok(blob) = st.put_blob(&meta_bytes, "application/json") {
                output_meta_ref = Some(blob);
            }
        }
    }

    let compress_enabled = opts
        .compress_override
        .unwrap_or(features.enable_bash_compress);
    let compress_cfg = opts.compress_config.unwrap_or_default();

    let (mut output, compressed, error_context) = match status {
        ExecStatus::Succeeded => {
            if compress_enabled {
                let (folded, did_fold) = fold_exit_zero_output(&combined, &compress_cfg);
                (folded, did_fold, None)
            } else {
                (combined, false, None)
            }
        }
        ExecStatus::Failed | ExecStatus::TimedOut | ExecStatus::Cancelled => {
            let extract = extract_error_context(&combined, DEFAULT_ERROR_CONTEXT_RADIUS);
            let rendered = if extract.rendered.is_empty() {
                match status {
                    ExecStatus::TimedOut => format!(
                        "[bash timed out after {} ms with no captured output]",
                        outcome.duration_ms
                    ),
                    ExecStatus::Cancelled => "[bash cancelled with no captured output]".to_owned(),
                    ExecStatus::Failed => format!(
                        "[bash exited with code {:?} and no captured output]",
                        outcome.exit_code
                    ),
                    ExecStatus::Succeeded => unreachable!(),
                }
            } else {
                extract.rendered.clone()
            };
            (rendered, false, Some(extract))
        }
    };

    if !warnings.is_empty() {
        let notice = warnings
            .iter()
            .map(|w| format!("[warning: {w}]"))
            .collect::<Vec<_>>()
            .join("\n");
        if output.is_empty() {
            output = notice;
        } else {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&notice);
        }
    }

    let job_state = match status {
        ExecStatus::Succeeded => JobState::Succeeded,
        ExecStatus::Failed | ExecStatus::TimedOut => JobState::Failed,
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
    if owns_job { jobs.finish_job(&job_id, job_state, outcome.exit_code, refs, job_err); }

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
        raw_stdout: outcome.stdout.raw,
        raw_stderr: outcome.stderr.raw,
        error_context,
        duration_ms: outcome.duration_ms,
        output_ref,
        output_meta_ref,
        evidence_handle: None,
        evidence_hint: None,
    }
}

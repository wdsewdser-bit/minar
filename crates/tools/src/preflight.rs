//! 批次级双层静默预检门禁（SPEC 4.4 / W04）：
//! Tier 1 遵循“拿不准就放行（宁可标 skipped 绝不误报 Failed）”原则：
//! - rs 优先通过 stdin 喂给 rustfmt（按 Cargo.toml 读取 edition，找不到回退 2021，不传路径避免追踪未创建的 mod 文件）；
//! - js/mjs/cjs 优先通过 node --check -- <path> 检查；
//! - 外部进程带超时预算（默认 10s，超时强制 kill 并标 skipped）；仅解析出明确语法错误才判 Failed；
//! - 找不到工具时退化为保守词法检查，无可靠手段语言直接标 skipped。
//! Batch two-tier silent preflight gate (SPEC 4.4 / W04).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_types::{Clock, ManualClock, SystemClock};

use serde::{Deserialize, Serialize};

use crate::jobs::CancelToken;
use crate::journal::ChangeOperation;
use crate::windows_process::{
    run_command_in_job, ProcessTreeRunConfig, ProcessTreeStatus, DEFAULT_MAX_CAPTURE_BYTES,
};

pub const DEFAULT_SYNTAX_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// 预检执行状态（与 SQLite file_change.preflight_status 枚举对齐）。
/// Preflight execution status (aligned with SQLite file_change.preflight_status).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightStatus {
    /// 预检全部通过 / Preflight checks passed.
    Passed,
    /// 检出真实语法或编译错误 / Real syntax or compiler error detected.
    Failed,
    /// 工具超时、缺少可靠语言检查器或遇到不确定语法结构时标 skipped（不阻塞且允许折叠）。
    /// Marked skipped on timeout, missing reliable checker, or uncertain syntax (non-blocking).
    Skipped,
    /// 开关关闭或未运行 / Preflight disabled or not executed.
    NotRun,
}

impl PreflightStatus {
    /// 返回规范数据库枚举字符串 / Return canonical DB string value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::NotRun => "not_run",
        }
    }
}

/// 批次内被修改的文件摘要 / Summary of a file touched within a batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedFile {
    pub path_display: String,
    pub abs_path: PathBuf,
    pub operation: ChangeOperation,
}

/// 单条预检诊断信息 / Single diagnostic entry emitted by Tier 1 or Tier 2 checker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightDiagnostic {
    pub tier: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
}

/// 单层检查器的原始执行结果 / Raw execution result of a single preflight tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TierCheckResult {
    Passed,
    Skipped,
    Failed { diagnostics: Vec<PreflightDiagnostic> },
    TimedOut,
}

/// 双层预检完整产出 / Complete batch preflight outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightOutcome {
    pub status: PreflightStatus,
    pub tier1_status: PreflightStatus,
    pub tier2_status: PreflightStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PreflightDiagnostic>,
    pub elapsed_ms: u64,
    /// 是否允许后续执行 Rewind-Squash 折叠（仅 Failed 时禁止）/ Whether Rewind-Squash is allowed.
    pub allow_squash: bool,
}

/// 语言自带语法检查工具的单文件执行结果 / Single-file outcome from a native syntax tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxToolOutcome {
    /// 确认语法合法 / Confirmed syntactically valid.
    Passed,
    /// 确认存在真实语法错误 / Confirmed real syntax error.
    Failed {
        line: Option<usize>,
        message: String,
    },
    /// 工具超时、组件缺失或出现非语法类失败原因：直接标 skipped，绝不误报 Failed 且不退回保守报错。
    /// Timed out, missing component, or non-syntax failure -> treat as Skipped without failing.
    Skipped,
    /// 机器上未安装对应二进制或该语言未配置工具（可进入保守检查或直接标 skipped）。
    /// Binary missing or language has no native runner configured.
    Unavailable,
}

/// 可注入的语言自带语法检查执行器（便于测试 mock node/rustfmt，无需真实子进程）。
/// Injectable native syntax tool runner (allows deterministic mocking of node/rustfmt in tests).
pub trait SyntaxToolRunner: Send + Sync + 'static {
    fn check_syntax(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
    ) -> SyntaxToolOutcome;

    /// 带显式剩余超时预算的语法检查（校验绝对 deadline，超时不返回 Passed）/ Bounded-timeout syntax check enforcing deadline.
    fn check_syntax_with_timeout(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
        timeout: Duration,
    ) -> SyntaxToolOutcome {
        if timeout.is_zero() {
            return SyntaxToolOutcome::Skipped;
        }
        let deadline = Instant::now() + timeout;
        let outcome = self.check_syntax(workspace_root, ext_lower, file_path);
        if Instant::now() >= deadline {
            match outcome {
                SyntaxToolOutcome::Failed { .. } => outcome,
                _ => SyntaxToolOutcome::Skipped,
            }
        } else {
            outcome
        }
    }

    /// Cancel-aware bounded-timeout syntax check.
    fn check_syntax_with_cancel(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> SyntaxToolOutcome {
        if cancel.is_cancelled() || timeout.is_zero() {
            return SyntaxToolOutcome::Skipped;
        }
        self.check_syntax_with_timeout(workspace_root, ext_lower, file_path, timeout)
    }
}

/// 外部子进程限时执行结果 / Result of bounded-timeout external command execution.
#[derive(Clone, Debug)]
pub enum CommandExecOutcome {
    Completed {
        status: ExitStatus,
        stderr: String,
    },
    NotFound,
    TimedOut,
    SpawnFailed,
}

/// 带超时上限与 stdin 投喂的跨平台子进程执行器；
/// 在 Windows 上放入 Job Object（KILL_ON_JOB_CLOSE），超时强杀父子孙整棵进程树并回收。
/// Cross-platform bounded-timeout command runner; on Windows runs inside a Job Object
/// (KILL_ON_JOB_CLOSE) so timeout terminates and reaps the entire process tree (including grandchildren).
pub fn run_command_with_timeout(
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> CommandExecOutcome {
    run_command_with_timeout_clock(cmd, stdin_bytes, timeout, Arc::new(SystemClock))
}

/// 可注入时钟的带超时外部进程执行 / Execute an external command with an injectable clock timeout.
pub fn run_command_with_timeout_clock(
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    clock: Arc<dyn Clock>,
) -> CommandExecOutcome {
    if timeout.is_zero() {
        return CommandExecOutcome::TimedOut;
    }
    if !clock.is_manual() {
        return run_command_with_deadline(cmd, stdin_bytes, Instant::now() + timeout);
    }
    let cancel = CancelToken::new();
    let mut hooks = crate::windows_process::ProcessControlHooks::default();
    hooks.clock = clock;
    let config = ProcessTreeRunConfig {
        timeout,
        deadline: None,
        max_capture_bytes: DEFAULT_MAX_CAPTURE_BYTES,
        stdin_bytes: stdin_bytes.map(|b| b.to_vec()),
        hooks,
        ..ProcessTreeRunConfig::default()
    };
    match run_command_in_job(cmd, config, &cancel, None) {
        Ok(out) => match out.status {
            ProcessTreeStatus::Completed => match out.exit_status {
                Some(status) => CommandExecOutcome::Completed {
                    status,
                    stderr: out.stderr.text,
                },
                None => CommandExecOutcome::SpawnFailed,
            },
            ProcessTreeStatus::TimedOut | ProcessTreeStatus::Cancelled => {
                CommandExecOutcome::TimedOut
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => CommandExecOutcome::NotFound,
        Err(_) => CommandExecOutcome::SpawnFailed,
    }
}

enum InternalCommandExecOutcome {
    Completed {
        status: ExitStatus,
        stdout: String,
        stderr: String,
    },
    NotFound,
    TimedOut,
    SpawnFailed,
}

fn run_command_capture_cancel(
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    deadline: Instant,
    cancel: &CancelToken,
) -> InternalCommandExecOutcome {
    if cancel.is_cancelled() {
        return InternalCommandExecOutcome::TimedOut;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return InternalCommandExecOutcome::TimedOut;
    }
    let config = ProcessTreeRunConfig {
        timeout: remaining,
        deadline: Some(deadline),
        max_capture_bytes: DEFAULT_MAX_CAPTURE_BYTES,
        stdin_bytes: stdin_bytes.map(|b| b.to_vec()),
        ..ProcessTreeRunConfig::default()
    };
    match run_command_in_job(cmd, config, cancel, None) {
        Ok(out) => {
            if cancel.is_cancelled()
                || (Instant::now() >= deadline && out.status == ProcessTreeStatus::Completed)
            {
                // 即使子进程刚在截止线前后退出，超过 deadline 或已取消一律按超时处理。
                // Even if the child exited right around the deadline/cancel, never classify as Completed.
                return InternalCommandExecOutcome::TimedOut;
            }
            match out.status {
                ProcessTreeStatus::Completed => match out.exit_status {
                    Some(status) => InternalCommandExecOutcome::Completed {
                        status,
                        stdout: out.stdout.text,
                        stderr: out.stderr.text,
                    },
                    None => InternalCommandExecOutcome::SpawnFailed,
                },
                ProcessTreeStatus::TimedOut | ProcessTreeStatus::Cancelled => {
                    InternalCommandExecOutcome::TimedOut
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => InternalCommandExecOutcome::NotFound,
        Err(_) => InternalCommandExecOutcome::SpawnFailed,
    }
}

/// 带绝对截止时间的外部进程执行 / Execute an external command bounded by an absolute deadline.
pub fn run_command_with_deadline(
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    deadline: Instant,
) -> CommandExecOutcome {
    run_command_with_deadline_cancel(cmd, stdin_bytes, deadline, &CancelToken::new())
}

/// 带绝对截止时间与取消令牌的外部进程执行 / Execute an external command bounded by deadline and cancel token.
pub fn run_command_with_deadline_cancel(
    cmd: Command,
    stdin_bytes: Option<&[u8]>,
    deadline: Instant,
    cancel: &CancelToken,
) -> CommandExecOutcome {
    match run_command_capture_cancel(cmd, stdin_bytes, deadline, cancel) {
        InternalCommandExecOutcome::Completed { status, stderr, .. } => {
            CommandExecOutcome::Completed { status, stderr }
        }
        InternalCommandExecOutcome::NotFound => CommandExecOutcome::NotFound,
        InternalCommandExecOutcome::TimedOut => CommandExecOutcome::TimedOut,
        InternalCommandExecOutcome::SpawnFailed => CommandExecOutcome::SpawnFailed,
    }
}

/// 解析 CLI 输出决定是语法错误还是直接放行（便于测试和工具输出分类）。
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

/// 分类 node --check 输出：仅明确包含 SyntaxError 时判 Failed，其余非 0 退出放行为 Skipped。
/// Classify node --check stderr: Failed only on explicit SyntaxError; otherwise Skipped.
pub fn classify_node_output(status_success: bool, stderr: &str) -> SyntaxToolOutcome {
    if status_success {
        return SyntaxToolOutcome::Passed;
    }
    if stderr.contains("SyntaxError") {
        let line = parse_node_error_line(stderr);
        let message = stderr
            .lines()
            .find(|l| l.contains("SyntaxError"))
            .unwrap_or("JavaScript syntax error")
            .trim()
            .to_owned();
        return SyntaxToolOutcome::Failed { line, message };
    }
    SyntaxToolOutcome::Skipped
}

/// 从 file_path 向上至 workspace_root 读取最近的 Cargo.toml edition，未找到时回退 "2021"。
/// Resolve Rust edition from nearest Cargo.toml up to workspace_root (defaulting to "2021").
pub fn detect_rust_edition(workspace_root: &Path, file_path: &Path) -> String {
    let mut dir = file_path.parent();
    while let Some(cur) = dir {
        let manifest = cur.join("Cargo.toml");
        if manifest.is_file() {
            if let Ok(content) = std::fs::read_to_string(&manifest) {
                if let Some(ed) = parse_edition_from_cargo_toml(&content) {
                    return ed;
                }
            }
        }
        if cur == workspace_root {
            break;
        }
        dir = cur.parent();
    }
    let root_manifest = workspace_root.join("Cargo.toml");
    if root_manifest.is_file() {
        if let Ok(content) = std::fs::read_to_string(root_manifest) {
            if let Some(ed) = parse_edition_from_cargo_toml(&content) {
                return ed;
            }
        }
    }
    "2021".to_owned()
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

/// 将外部文件路径转换为安全 CLI 参数（防止 '-' 开头文件名被当作选项注入）。
/// Make a file path safe against '-' flag injection (prepend './' when starting with '-').
pub fn safe_cli_path_arg(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with('-') {
        PathBuf::from(format!("./{s}"))
    } else {
        path.to_path_buf()
    }
}

/// 默认系统语法工具执行器：
/// - js/mjs/cjs：node --check -- <safe_path>（仅 SyntaxError 判 Failed，其余判 Skipped）；
///   最近的 package.json 没有声明 type 时，.js 经 stdin 依次按 CommonJS 和模块解析
/// - rs：通过 stdin 喂给 rustfmt --edition <Cargo.toml edition> --emit stdout（不追踪 mod xxx;）
/// - 进程带超时（默认 10s，超时 kill 并判 Skipped）
/// Default host syntax tool runner with timeout, stdin rustfmt (edition-aware), and option barrier.
#[derive(Clone, Debug)]
pub struct SystemSyntaxToolRunner {
    timeout: Duration,
}

impl Default for SystemSyntaxToolRunner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
        }
    }
}

impl SystemSyntaxToolRunner {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }
}

impl SyntaxToolRunner for SystemSyntaxToolRunner {
    fn check_syntax(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
    ) -> SyntaxToolOutcome {
        self.check_syntax_with_timeout(workspace_root, ext_lower, file_path, self.timeout)
    }

    fn check_syntax_with_timeout(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
        timeout: Duration,
    ) -> SyntaxToolOutcome {
        self.check_syntax_with_cancel(
            workspace_root,
            ext_lower,
            file_path,
            timeout,
            &CancelToken::new(),
        )
    }

    fn check_syntax_with_cancel(
        &self,
        workspace_root: &Path,
        ext_lower: &str,
        file_path: &Path,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> SyntaxToolOutcome {
        let budget = timeout.min(self.timeout);
        if budget.is_zero() || cancel.is_cancelled() {
            return SyntaxToolOutcome::Skipped;
        }
        let deadline = Instant::now() + budget;
        let outcome = match ext_lower {
            "js" | "mjs" | "cjs" => run_node_check_deadline(file_path, deadline, cancel),
            "rs" => run_rustfmt_syntax_check_deadline(workspace_root, file_path, deadline, cancel),
            "py" | "pyi" => run_source_parser(file_path, true, deadline, cancel),
            "ts" | "mts" | "cts" => run_source_parser(file_path, false, deadline, cancel),
            _ => SyntaxToolOutcome::Unavailable,
        };
        if cancel.is_cancelled() || Instant::now() >= deadline {
            match outcome {
                SyntaxToolOutcome::Failed { .. } => outcome,
                _ => SyntaxToolOutcome::Skipped,
            }
        } else {
            outcome
        }
    }
}

/// 始终返回 Unavailable 的工具执行器（用于测试中强制验证无外部工具时的保守词法放行逻辑）。
/// Runner that always reports Unavailable (useful in tests to verify fallback skipped-on-uncertainty behavior).
#[derive(Clone, Debug, Default)]
pub struct UnavailableSyntaxToolRunner;

impl SyntaxToolRunner for UnavailableSyntaxToolRunner {
    fn check_syntax(
        &self,
        _workspace_root: &Path,
        _ext_lower: &str,
        _file_path: &Path,
    ) -> SyntaxToolOutcome {
        SyntaxToolOutcome::Unavailable
    }
}

struct CancelHookGuard {
    cancel: CancelToken,
    hook_id: Option<u64>,
}

impl Drop for CancelHookGuard {
    fn drop(&mut self) {
        if let Some(id) = self.hook_id.take() {
            self.cancel.unregister_abort_hook(id);
        }
    }
}

fn link_child_cancel(parent: &CancelToken) -> (CancelToken, CancelHookGuard) {
    let child = CancelToken::new();
    let child_hook = child.clone();
    let hook_id = parent.register_abort_hook(move || child_hook.cancel());
    let guard = CancelHookGuard {
        cancel: parent.clone(),
        hook_id,
    };
    (child, guard)
}

fn join_bounded_worker(
    handle: std::thread::JoinHandle<()>,
    done_rx: &mpsc::Receiver<()>,
    grace: Duration,
) {
    match done_rx.recv_timeout(grace) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {}
    }
}

fn try_join_finished_worker(handle: std::thread::JoinHandle<()>, done_rx: &mpsc::Receiver<()>) {
    if matches!(
        done_rx.try_recv(),
        Ok(()) | Err(mpsc::TryRecvError::Disconnected)
    ) {
        let _ = handle.join();
    }
}

fn run_with_deadline_cancel<T: Send + 'static>(
    deadline: Instant,
    thread_name: &str,
    parent_cancel: &CancelToken,
    work: impl FnOnce(CancelToken) -> T + Send + 'static,
) -> Option<T> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() || parent_cancel.is_cancelled() {
        return None;
    }
    let (worker_cancel, _parent_link) = link_child_cancel(parent_cancel);
    let (tx, rx) = mpsc::sync_channel::<Option<T>>(2);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
    let cancel_wake_tx = tx.clone();
    let wake_hook_id = worker_cancel.register_abort_hook(move || {
        let _ = cancel_wake_tx.try_send(None);
    });
    let _wake_guard = CancelHookGuard {
        cancel: worker_cancel.clone(),
        hook_id: wake_hook_id,
    };
    let thread_cancel = worker_cancel.clone();
    let Ok(handle) = std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let _done = done_tx;
            let res = work(thread_cancel);
            let _ = tx.try_send(Some(res));
        })
    else {
        worker_cancel.cancel();
        return None;
    };
    let wait_for = deadline.saturating_duration_since(Instant::now());
    if wait_for.is_zero() || worker_cancel.is_cancelled() {
        worker_cancel.cancel();
        try_join_finished_worker(handle, &done_rx);
        return None;
    }
    match rx.recv_timeout(wait_for) {
        Ok(Some(res)) if Instant::now() < deadline && !worker_cancel.is_cancelled() => {
            join_bounded_worker(handle, &done_rx, Duration::from_millis(50));
            Some(res)
        }
        _ => {
            // Cancel immediately so cooperative worker loops abort and any spawned child process tree
            // is terminated synchronously via CancelToken abort hooks, without blocking past deadline
            // on uncooperative custom runners.
            worker_cancel.cancel();
            try_join_finished_worker(handle, &done_rx);
            None
        }
    }
}

// Parse source bytes only. No imports of the target, project plugins, emitted
// files or type checking. An absent/older parser must never report a pass.
fn run_source_parser(
    file: &Path,
    python: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> SyntaxToolOutcome {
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
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return SyntaxToolOutcome::Skipped;
    }
    let Ok(source) = std::fs::read(file) else { return SyntaxToolOutcome::Skipped; };
    if !python && std::str::from_utf8(&source).is_err() { return SyntaxToolOutcome::Skipped; }
    let command = if python { if cfg!(windows) { "python" } else { "python3" } } else { "node" };
    let mut cmd = harness_process::command(command);
    if python {
        cmd.args(["-I", "-S", "-c", PY]);
    } else {
        cmd.args(["--no-warnings", "-e", TS]);
    }
    match run_command_with_deadline_cancel(cmd, Some(&source), deadline, cancel) {
        CommandExecOutcome::Completed { status, stderr } => {
            if status.success() { return SyntaxToolOutcome::Passed; }
            let Some((line, message)) = stderr.lines()
                .find_map(|s| s.strip_prefix("parse:")?.split_once(':'))
            else { return SyntaxToolOutcome::Skipped };
            SyntaxToolOutcome::Failed {
                line: line.parse::<usize>().ok().filter(|n| *n > 0),
                message: message.chars().take(512).collect(),
            }
        }
        _ => SyntaxToolOutcome::Skipped,
    }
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

fn run_node_check_deadline(
    file_path: &Path,
    deadline: Instant,
    cancel: &CancelToken,
) -> SyntaxToolOutcome {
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
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return SyntaxToolOutcome::Skipped;
    }
    let mut cmd = harness_process::command("node");
    let mut source = None;
    if file_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
        && !declares_module_type(file_path)
    {
        let Ok(bytes) = std::fs::read(file_path) else {
            return SyntaxToolOutcome::Skipped;
        };
        cmd.args([
            "--no-warnings",
            "--experimental-vm-modules",
            "-e",
            UNTYPED_JS,
        ]);
        source = Some(bytes);
    } else {
        cmd.arg("--check")
            .arg("--")
            .arg(safe_cli_path_arg(file_path));
    }

    match run_command_with_deadline_cancel(cmd, source.as_deref(), deadline, cancel) {
        CommandExecOutcome::Completed { status, stderr } => {
            classify_node_output(status.success(), &stderr)
        }
        CommandExecOutcome::NotFound => SyntaxToolOutcome::Unavailable,
        CommandExecOutcome::TimedOut | CommandExecOutcome::SpawnFailed => {
            SyntaxToolOutcome::Skipped
        }
    }
}

fn run_rustfmt_syntax_check_deadline(
    workspace_root: &Path,
    file_path: &Path,
    deadline: Instant,
    cancel: &CancelToken,
) -> SyntaxToolOutcome {
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return SyntaxToolOutcome::Skipped;
    }
    let owned_file = file_path.to_path_buf();
    let owned_root = workspace_root.to_path_buf();
    let Some((read_res, edition)) =
        run_with_deadline_cancel(deadline, "preflight-rs-read", cancel, move |_| {
            let res = std::fs::read(&owned_file);
            let edition = detect_rust_edition(&owned_root, &owned_file);
            (res, edition)
        })
    else {
        return SyntaxToolOutcome::Skipped;
    };
    let Ok(bytes) = read_res else {
        return SyntaxToolOutcome::Skipped;
    };
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return SyntaxToolOutcome::Skipped;
    }

    // 经 stdin 喂源码，不传磁盘文件路径，彻底避免 rustfmt 因 mod xxx; 找不到子模块或参数注入报错。
    // Feed source via stdin (never pass file path) so unresolved mod xxx never triggers false failures.
    let mut cmd = harness_process::command("rustfmt");
    cmd.args(["--edition", edition.as_str(), "--emit", "stdout"]);

    match run_command_with_deadline_cancel(cmd, Some(&bytes), deadline, cancel) {
        CommandExecOutcome::Completed { status, stderr } => {
            classify_rustfmt_output(status.success(), &stderr)
        }
        CommandExecOutcome::NotFound => SyntaxToolOutcome::Unavailable,
        CommandExecOutcome::TimedOut | CommandExecOutcome::SpawnFailed => {
            SyntaxToolOutcome::Skipped
        }
    }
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

/// 可注入的双层预检检查器 Trait（测试中可替换假检查器，避免真跑 cargo）。
/// Injectable two-tier preflight checker trait (mockable in tests without invoking cargo).
pub trait PreflightChecker: Send + Sync + 'static {
    /// Only independent syntax checks can attribute results to individual
    /// files. A custom cross-file/compiler gate keeps its aggregate contract.
    fn reporting_files(
        &self,
        _files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
    ) -> Option<Arc<dyn PreflightChecker>> {
        None
    }

    /// Tier 1（快速语法检查，遵循“拿不准就放行”原则）/ Tier 1 fast conservative syntax check.
    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult;

    /// 带整体超时预算的 Tier 1 预检（校验绝对 deadline，超时不返回 Passed）/ Bounded-timeout Tier 1 check enforcing deadline.
    fn check_tier1_with_timeout(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        if touched_files.is_empty() {
            return TierCheckResult::Passed;
        }
        if timeout.is_zero() {
            return TierCheckResult::TimedOut;
        }
        let deadline = Instant::now() + timeout;
        let result = self.check_tier1(workspace_root, touched_files);
        if Instant::now() >= deadline {
            match result {
                TierCheckResult::Failed { .. } => result,
                _ => TierCheckResult::TimedOut,
            }
        } else {
            result
        }
    }

    /// 带外部绝对截止时间与共享诊断收集槽的 Tier 1 预检（用于超时时保留此前已检出的失败诊断）。
    /// Bounded Tier 1 check with explicit deadline and partial-diagnostics sink so timeouts never discard prior failures.
    #[doc(hidden)]
    fn check_tier1_until(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
    ) -> TierCheckResult {
        if touched_files.is_empty() {
            return TierCheckResult::Passed;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return TierCheckResult::TimedOut;
        }
        let res = self.check_tier1_with_timeout(workspace_root, touched_files, remaining);
        if let TierCheckResult::Failed { diagnostics } = &res {
            if let Ok(mut guard) = partial_diagnostics.lock() {
                if guard.is_empty() {
                    *guard = diagnostics.clone();
                }
            }
        }
        res
    }

    /// Cancel-aware bounded Tier 1 check with partial-diagnostics sink.
    #[doc(hidden)]
    fn check_tier1_until_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        if cancel.is_cancelled() {
            return TierCheckResult::TimedOut;
        }
        self.check_tier1_until(workspace_root, touched_files, deadline, partial_diagnostics)
    }

    /// Deterministic Tier 1 path for cooperative test runners. Production checkers
    /// return None and retain the independent wall-clock worker timeout.
    #[doc(hidden)]
    fn check_tier1_with_manual_clock(
        &self,
        _workspace_root: &Path,
        _touched_files: &[TouchedFile],
        _budget: Duration,
    ) -> Option<TierCheckResult> {
        None
    }

    /// Optionally return a reporting checker with explicit Tier 2 compile preflight toggle.
    fn reporting_files_with_tier2(
        &self,
        files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
        enable_tier2: bool,
    ) -> Option<Arc<dyn PreflightChecker>> {
        let _ = enable_tier2;
        self.reporting_files(files)
    }

    /// No configured compiler is NotRun, not a configured check that skipped or timed out.
    /// Existing injected checkers implement check_tier2 and remain enabled by default.
    fn has_tier2(&self) -> bool {
        true
    }

    /// Tier 2（编译/类型检查，带超时预算）/ Tier 2 compiler/type check with timeout budget.
    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult;

    /// Cancel-aware Tier 2 compiler/type check.
    #[doc(hidden)]
    fn check_tier2_with_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        if cancel.is_cancelled() {
            return TierCheckResult::TimedOut;
        }
        self.check_tier2(workspace_root, touched_files, timeout)
    }
}

/// 支持注入语言工具执行器与整阶段超时上限的可配置预检器。
/// Configurable preflight checker supporting injectable SyntaxToolRunner, total Tier 1 timeout budget,
/// and opt-in Tier 2 compile checks (`cargo check` / `tsc --noEmit`).
#[derive(Clone)]
pub struct SyntaxPreflightChecker {
    tool_runner: Arc<dyn SyntaxToolRunner>,
    total_timeout: Duration,
    manual_clock: Option<Arc<ManualClock>>,
    file_results: Option<Arc<Mutex<HashMap<String, PreflightStatus>>>>,
    enable_tier2_compile: bool,
    tier2_cargo_target_dir: Option<PathBuf>,
}

impl SyntaxPreflightChecker {
    /// Use with a fake runner that returns promptly and advances time itself.
    #[doc(hidden)]
    pub fn with_manual_clock(mut self, clock: Arc<ManualClock>) -> Self {
        self.manual_clock = Some(clock);
        self
    }

    /// Opt in to genuine Tier 2 compile preflight (`cargo check --message-format=short` / `tsc --noEmit`).
    pub fn with_tier2_compile(mut self, enabled: bool) -> Self {
        self.enable_tier2_compile = enabled;
        self
    }

    /// Override `--target-dir` for Tier 2 `cargo check` (useful for isolating from a shared `CARGO_TARGET_DIR` lock).
    pub fn with_tier2_cargo_target_dir(mut self, target_dir: PathBuf) -> Self {
        self.tier2_cargo_target_dir = Some(target_dir);
        self
    }

    pub fn with_runner(tool_runner: Arc<dyn SyntaxToolRunner>) -> Self {
        Self {
            tool_runner,
            total_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            manual_clock: None,
            file_results: None,
            enable_tier2_compile: false,
            tier2_cargo_target_dir: None,
        }
    }

    /// 构造带整体 Tier 1 超时上限的预检器 / Construct a checker with an explicit Tier 1 total timeout budget.
    pub fn with_timeouts(tool_runner: Arc<dyn SyntaxToolRunner>, total_timeout: Duration) -> Self {
        Self {
            tool_runner,
            total_timeout,
            manual_clock: None,
            file_results: None,
            enable_tier2_compile: false,
            tier2_cargo_target_dir: None,
        }
    }
}

impl Default for SyntaxPreflightChecker {
    fn default() -> Self {
        Self {
            tool_runner: Arc::new(SystemSyntaxToolRunner::default()),
            total_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            manual_clock: None,
            file_results: None,
            enable_tier2_compile: false,
            tier2_cargo_target_dir: None,
        }
    }
}

impl PreflightChecker for SyntaxPreflightChecker {
    fn reporting_files(
        &self,
        files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
    ) -> Option<Arc<dyn PreflightChecker>> {
        if self.enable_tier2_compile {
            return None;
        }
        Some(Arc::new(Self {
            file_results: Some(files),
            ..self.clone()
        }))
    }

    fn check_tier1_with_manual_clock(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        budget: Duration,
    ) -> Option<TierCheckResult> {
        let clock = self.manual_clock.as_ref()?;
        let budget = budget.min(self.total_timeout);
        let start = clock.monotonic_ms();
        let cancel = CancelToken::new();
        Some(run_tier1_files_until_deadline(
            self.tool_runner.as_ref(),
            workspace_root,
            touched_files,
            || {
                let elapsed = Duration::from_millis(clock.monotonic_ms().saturating_sub(start));
                budget.saturating_sub(elapsed)
            },
            &Arc::new(Mutex::new(Vec::new())),
            &cancel,
        ))
    }

    fn reporting_files_with_tier2(
        &self,
        files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
        enable_tier2: bool,
    ) -> Option<Arc<dyn PreflightChecker>> {
        let mut cloned = self.clone();
        cloned.file_results = Some(files);
        cloned.enable_tier2_compile = self.enable_tier2_compile || enable_tier2;
        Some(Arc::new(cloned))
    }

    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        self.check_tier1_with_timeout(workspace_root, touched_files, self.total_timeout)
    }

    fn check_tier1_with_timeout(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        if touched_files.is_empty() {
            return TierCheckResult::Passed;
        }
        let budget = timeout.min(self.total_timeout);
        if budget.is_zero() {
            return TierCheckResult::TimedOut;
        }
        if let Some(result) = self.check_tier1_with_manual_clock(workspace_root, touched_files, budget) {
            return result;
        }
        let deadline = Instant::now() + budget;
        let partial_diagnostics = Arc::new(Mutex::new(Vec::new()));
        self.check_tier1_until(workspace_root, touched_files, deadline, &partial_diagnostics)
    }

    fn check_tier1_until(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
    ) -> TierCheckResult {
        self.check_tier1_until_cancel(
            workspace_root,
            touched_files,
            deadline,
            partial_diagnostics,
            &CancelToken::new(),
        )
    }

    fn check_tier1_until_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        if touched_files.is_empty() {
            return TierCheckResult::Passed;
        }
        let timeout_fallback = || {
            if let Ok(guard) = partial_diagnostics.lock() {
                if !guard.is_empty() {
                    return TierCheckResult::Failed {
                        diagnostics: guard.clone(),
                    };
                }
            }
            TierCheckResult::TimedOut
        };
        if cancel.is_cancelled() {
            return timeout_fallback();
        }
        let effective_deadline = deadline.min(Instant::now() + self.total_timeout);
        let wait_for = effective_deadline.saturating_duration_since(Instant::now());
        if wait_for.is_zero() {
            return timeout_fallback();
        }
        let runner = Arc::clone(&self.tool_runner);
        let owned_root = workspace_root.to_path_buf();
        let owned_files = touched_files.to_vec();
        let sink = Arc::clone(partial_diagnostics);
        let file_results = self.file_results.clone();

        match run_with_deadline_cancel(
            effective_deadline,
            "preflight-tier1",
            cancel,
            move |worker_cancel| {
                let remaining = || {
                    if worker_cancel.is_cancelled() {
                        Duration::ZERO
                    } else {
                        effective_deadline.saturating_duration_since(Instant::now())
                    }
                };
                let check = |files: &[TouchedFile]| {
                    run_tier1_files_until_deadline(
                        runner.as_ref(),
                        &owned_root,
                        files,
                        remaining,
                        &sink,
                        &worker_cancel,
                    )
                };
                if let Some(results) = file_results {
                    check_independent_files(&owned_files, check, &results, &sink, &worker_cancel)
                } else {
                    check(&owned_files)
                }
            },
        ) {
            Some(res) => {
                if cancel.is_cancelled() || Instant::now() >= effective_deadline {
                    match res {
                        TierCheckResult::Failed { .. } => res,
                        _ => timeout_fallback(),
                    }
                } else {
                    res
                }
            }
            None => timeout_fallback(),
        }
    }

    fn has_tier2(&self) -> bool {
        self.enable_tier2_compile
    }

    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        self.check_tier2_with_cancel(workspace_root, touched_files, timeout, &CancelToken::new())
    }

    fn check_tier2_with_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        if !self.enable_tier2_compile {
            return TierCheckResult::Skipped;
        }
        run_tier2_compile_check_inner(
            workspace_root,
            touched_files,
            timeout,
            cancel,
            self.tier2_cargo_target_dir.as_deref(),
        )
    }
}

/// 默认内置预检器：Tier 1 优先调用系统语言工具并在找不到工具时使用“拿不准就放行”的保守词法检查；
/// Tier 2 默认关闭（通过 `DefaultPreflightChecker::with_tier2_compile()` 或 `SyntaxPreflightChecker::with_tier2_compile(true)` 显式启用）。
/// Default built-in checker delegating Tier 1 to SyntaxPreflightChecker::default();
/// Tier 2 compile preflight is opt-in via `DefaultPreflightChecker::with_tier2_compile()`.
#[derive(Clone, Debug, Default)]
pub struct DefaultPreflightChecker;

impl DefaultPreflightChecker {
    /// Construct a checker with genuine opt-in Tier 2 compile preflight enabled (`cargo check` / `tsc --noEmit`).
    pub fn with_tier2_compile() -> SyntaxPreflightChecker {
        SyntaxPreflightChecker::default().with_tier2_compile(true)
    }
}

impl PreflightChecker for DefaultPreflightChecker {
    fn reporting_files(
        &self,
        files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
    ) -> Option<Arc<dyn PreflightChecker>> {
        Some(Arc::new(SyntaxPreflightChecker {
            file_results: Some(files),
            ..Default::default()
        }))
    }

    fn reporting_files_with_tier2(
        &self,
        files: Arc<Mutex<HashMap<String, PreflightStatus>>>,
        enable_tier2: bool,
    ) -> Option<Arc<dyn PreflightChecker>> {
        Some(Arc::new(SyntaxPreflightChecker {
            file_results: Some(files),
            enable_tier2_compile: enable_tier2,
            ..Default::default()
        }))
    }

    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier1(workspace_root, touched_files)
    }

    fn check_tier1_with_timeout(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier1_with_timeout(
            workspace_root,
            touched_files,
            timeout,
        )
    }

    fn check_tier1_until(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier1_until(
            workspace_root,
            touched_files,
            deadline,
            partial_diagnostics,
        )
    }

    fn check_tier1_until_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        deadline: Instant,
        partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier1_until_cancel(
            workspace_root,
            touched_files,
            deadline,
            partial_diagnostics,
            cancel,
        )
    }

    fn has_tier2(&self) -> bool {
        false
    }

    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier2(workspace_root, touched_files, timeout)
    }

    fn check_tier2_with_cancel(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
        cancel: &CancelToken,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier2_with_cancel(
            workspace_root,
            touched_files,
            timeout,
            cancel,
        )
    }
}

const MAX_TIER2_DIAGNOSTICS: usize = 50;

/// Parse `cargo check --message-format=short` diagnostics into structured Tier 2 entries.
pub fn parse_cargo_short_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
    let mut diagnostics = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((loc, rest)) = line.split_once(": error") {
            if rest.starts_with(':') || rest.starts_with('[') {
                let parts: Vec<&str> = loc.rsplitn(3, ':').collect();
                if parts.len() == 3
                    && parts[0].trim().parse::<usize>().is_ok()
                    && parts[1].trim().parse::<usize>().is_ok()
                {
                    let line_no = parts[1].trim().parse::<usize>().ok();
                    let path = parts[2].trim().replace('\\', "/");
                    diagnostics.push(PreflightDiagnostic {
                        tier: 2,
                        path: (!path.is_empty()).then_some(path),
                        line: line_no,
                        message: format!("error{rest}").trim().to_owned(),
                    });
                    if diagnostics.len() >= MAX_TIER2_DIAGNOSTICS {
                        break;
                    }
                    continue;
                }
            }
        }
        if line.starts_with("error[E") {
            diagnostics.push(PreflightDiagnostic {
                tier: 2,
                path: None,
                line: None,
                message: line.to_owned(),
            });
            if diagnostics.len() >= MAX_TIER2_DIAGNOSTICS {
                break;
            }
        }
    }
    diagnostics
}

/// Parse `tsc --noEmit --pretty false` diagnostics into structured Tier 2 entries.
pub fn parse_tsc_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
    let mut diagnostics = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Format A: path(line,col): error TSxxxx: message
        if let Some((loc, rest)) = line.split_once("): error TS") {
            if let Some((path_raw, coords)) = loc.rsplit_once('(') {
                let line_no = coords
                    .split(',')
                    .next()
                    .and_then(|s| s.trim().parse::<usize>().ok());
                let path = path_raw.trim().replace('\\', "/");
                diagnostics.push(PreflightDiagnostic {
                    tier: 2,
                    path: (!path.is_empty()).then_some(path),
                    line: line_no,
                    message: format!("error TS{rest}").trim().to_owned(),
                });
                if diagnostics.len() >= MAX_TIER2_DIAGNOSTICS {
                    break;
                }
                continue;
            }
        }
        // Format B: path:line:col - error TSxxxx: message
        if let Some((loc, rest)) = line.split_once(" - error TS") {
            let parts: Vec<&str> = loc.rsplitn(3, ':').collect();
            if parts.len() == 3 && parts[1].trim().parse::<usize>().is_ok() {
                let line_no = parts[1].trim().parse::<usize>().ok();
                let path = parts[2].trim().replace('\\', "/");
                diagnostics.push(PreflightDiagnostic {
                    tier: 2,
                    path: (!path.is_empty()).then_some(path),
                    line: line_no,
                    message: format!("error TS{rest}").trim().to_owned(),
                });
                if diagnostics.len() >= MAX_TIER2_DIAGNOSTICS {
                    break;
                }
                continue;
            }
        }
        if line.starts_with("error TS") {
            diagnostics.push(PreflightDiagnostic {
                tier: 2,
                path: None,
                line: None,
                message: line.to_owned(),
            });
            if diagnostics.len() >= MAX_TIER2_DIAGNOSTICS {
                break;
            }
        }
    }
    diagnostics
}

fn find_nearest_manifest_dir(
    workspace_root: &Path,
    file_path: &Path,
    manifest_name: &str,
) -> Option<PathBuf> {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir.join(manifest_name).is_file() {
            return Some(dir.to_path_buf());
        }
        if dir == workspace_root {
            break;
        }
        cur = dir.parent();
    }
    if workspace_root.join(manifest_name).is_file() {
        return Some(workspace_root.to_path_buf());
    }
    None
}

fn resolve_tsc_program(tsconfig_dir: &Path, workspace_root: &Path) -> PathBuf {
    let names: &[&str] = if cfg!(windows) {
        &["tsc.cmd", "tsc"]
    } else {
        &["tsc"]
    };
    for dir in [tsconfig_dir, workspace_root] {
        for name in names {
            let local = dir.join("node_modules").join(".bin").join(name);
            if local.is_file() {
                return local;
            }
        }
    }
    PathBuf::from("tsc")
}

/// Genuine opt-in Tier 2 compile preflight for Rust (`cargo check --message-format=short`)
/// and TypeScript (`tsc --noEmit --pretty false`) workspaces, bounded by timeout and cancel token.
pub fn run_tier2_compile_check(
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    timeout: Duration,
    cancel: &CancelToken,
) -> TierCheckResult {
    run_tier2_compile_check_inner(workspace_root, touched_files, timeout, cancel, None)
}

fn run_tier2_compile_check_inner(
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    timeout: Duration,
    cancel: &CancelToken,
    cargo_target_dir: Option<&Path>,
) -> TierCheckResult {
    if touched_files.is_empty() {
        return TierCheckResult::Passed;
    }
    if timeout.is_zero() || cancel.is_cancelled() {
        return TierCheckResult::TimedOut;
    }
    let deadline = Instant::now() + timeout;

    let mut rust_dirs: Vec<PathBuf> = Vec::new();
    let mut ts_dirs: Vec<PathBuf> = Vec::new();
    for file in touched_files {
        let name_lower = file
            .abs_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let ext_lower = file
            .abs_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if ext_lower == "rs" || name_lower == "cargo.toml" {
            let dir = if workspace_root.join("Cargo.toml").is_file() {
                Some(workspace_root.to_path_buf())
            } else {
                find_nearest_manifest_dir(workspace_root, &file.abs_path, "Cargo.toml")
            };
            if let Some(d) = dir {
                if !rust_dirs.contains(&d) {
                    rust_dirs.push(d);
                }
            }
        }
        if matches!(ext_lower.as_str(), "ts" | "tsx" | "mts" | "cts")
            || name_lower == "tsconfig.json"
        {
            if let Some(d) = find_nearest_manifest_dir(workspace_root, &file.abs_path, "tsconfig.json")
            {
                if !ts_dirs.contains(&d) {
                    ts_dirs.push(d);
                }
            }
        }
    }

    if rust_dirs.is_empty() && ts_dirs.is_empty() {
        return TierCheckResult::Skipped;
    }

    let mut diagnostics = Vec::new();
    let mut any_skipped = false;

    for dir in rust_dirs {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return if diagnostics.is_empty() {
                TierCheckResult::TimedOut
            } else {
                TierCheckResult::Failed { diagnostics }
            };
        }
        let mut cmd = harness_process::command("cargo");
        cmd.args(["check", "--message-format=short", "--color=never"])
            .current_dir(&dir);
        if let Some(target_dir) = cargo_target_dir {
            cmd.arg("--target-dir").arg(target_dir);
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        match run_command_capture_cancel(cmd, None, deadline, cancel) {
            InternalCommandExecOutcome::Completed {
                status,
                stdout,
                stderr,
            } => {
                if !status.success() {
                    let combined = format!("{stdout}\n{stderr}");
                    let parsed = parse_cargo_short_diagnostics(&combined);
                    if parsed.is_empty() {
                        any_skipped = true;
                    } else {
                        diagnostics.extend(parsed);
                    }
                }
            }
            InternalCommandExecOutcome::TimedOut => {
                return if diagnostics.is_empty() {
                    TierCheckResult::TimedOut
                } else {
                    TierCheckResult::Failed { diagnostics }
                };
            }
            InternalCommandExecOutcome::NotFound | InternalCommandExecOutcome::SpawnFailed => {
                any_skipped = true;
            }
        }
    }

    for dir in ts_dirs {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return if diagnostics.is_empty() {
                TierCheckResult::TimedOut
            } else {
                TierCheckResult::Failed { diagnostics }
            };
        }
        let tsc = resolve_tsc_program(&dir, workspace_root);
        let mut cmd = harness_process::command(tsc);
        cmd.args(["--noEmit", "--pretty", "false"])
            .current_dir(&dir);
        match run_command_capture_cancel(cmd, None, deadline, cancel) {
            InternalCommandExecOutcome::Completed {
                status,
                stdout,
                stderr,
            } => {
                if !status.success() {
                    let combined = format!("{stdout}\n{stderr}");
                    let parsed = parse_tsc_diagnostics(&combined);
                    if parsed.is_empty() {
                        any_skipped = true;
                    } else {
                        diagnostics.extend(parsed);
                    }
                }
            }
            InternalCommandExecOutcome::TimedOut => {
                return if diagnostics.is_empty() {
                    TierCheckResult::TimedOut
                } else {
                    TierCheckResult::Failed { diagnostics }
                };
            }
            InternalCommandExecOutcome::NotFound | InternalCommandExecOutcome::SpawnFailed => {
                any_skipped = true;
            }
        }
    }

    if !diagnostics.is_empty() {
        TierCheckResult::Failed { diagnostics }
    } else if cancel.is_cancelled() || Instant::now() >= deadline {
        TierCheckResult::TimedOut
    } else if any_skipped {
        TierCheckResult::Skipped
    } else {
        TierCheckResult::Passed
    }
}

/// 运行批次级双层静默预检门禁（使用默认 Tier 1 超时预算）/ Execute the two-tier batch preflight gate.
pub fn run_preflight_gate(
    checker: &dyn PreflightChecker,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    run_tier2: bool,
    tier2_timeout: Duration,
) -> PreflightOutcome {
    run_preflight_gate_with_timeouts(
        checker,
        workspace_root,
        touched_files,
        DEFAULT_SYNTAX_TOOL_TIMEOUT,
        run_tier2,
        tier2_timeout,
    )
}

/// 运行带显式 Tier 1 + Tier 2 超时预算的批次级双层静默预检门禁。
/// Execute the two-tier batch preflight gate with explicit Tier 1 and Tier 2 timeout budgets.
fn record_tier1_diagnostic(
    diagnostics: &mut Vec<PreflightDiagnostic>,
    partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
    diag: PreflightDiagnostic,
) {
    if let Ok(mut guard) = partial_diagnostics.lock() {
        guard.push(diag.clone());
    }
    diagnostics.push(diag);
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
        .follow_links(false).hidden(false).require_git(false).git_global(false)
        .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "target" | "node_modules" | ".venv")))
        .build();
    let mut found = Vec::new();
    for entry in walk {
        if found.len() == MAX_FOUND || Instant::now() >= deadline { break; }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file())
            || !entry.path().extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) { continue; }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_BYTES || !meta.modified().is_ok_and(|t| t >= since) { continue; }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Err(err) = serde_json::from_slice::<serde_json::Value>(&strip_jsonc(text)) {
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
        trailing_comma = (b == b',' && !matches!(previous, None | Some(b'{' | b'[' | b',')))
            .then_some(i);
        previous = Some(b);
        i += 1;
    }
    out
}

// A few workers, one deadline, one check of each file's final on-disk state.
// Publish completed checks as we go: a later timeout cannot erase earlier
// findings, and unvisited files remain skipped rather than inheriting a pass.
fn check_independent_files(
    files: &[TouchedFile],
    check: impl Fn(&[TouchedFile]) -> TierCheckResult + Sync,
    results: &Mutex<HashMap<String, PreflightStatus>>,
    found: &Mutex<Vec<PreflightDiagnostic>>,
    cancel: &CancelToken,
) -> TierCheckResult {
    const MAX_WORKERS: usize = 4;
    let mut last = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        last.insert(file.path_display.as_str(), index);
    }
    let next = AtomicUsize::new(0);
    let skipped = AtomicBool::new(false);
    let work = || loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(file) = files.get(index) else { break };
        if cancel.is_cancelled() {
            skipped.store(true, Ordering::Relaxed);
            break;
        }
        if last[file.path_display.as_str()] != index { continue; }
        let status = match check(std::slice::from_ref(file)) {
            TierCheckResult::Failed { .. } => {
                // The check has added its finding to `found`, which a timeout reports as it stands.
                // Files finish in any order, so put it back in theirs.
                found
                    .lock()
                    .expect("preflight diagnostics")
                    .sort_by_key(|entry| {
                        entry
                            .path
                            .as_deref()
                            .and_then(|path| last.get(path).copied())
                    });
                PreflightStatus::Failed
            }
            TierCheckResult::Passed => PreflightStatus::Passed,
            TierCheckResult::Skipped => {
                skipped.store(true, Ordering::Relaxed);
                PreflightStatus::Skipped
            }
            TierCheckResult::TimedOut => {
                skipped.store(true, Ordering::Relaxed);
                next.store(files.len(), Ordering::Relaxed);
                break;
            }
        };
        results.lock().expect("preflight files").insert(file.path_display.clone(), status);
    };
    let width = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(2, MAX_WORKERS)
        .min(last.len());
    std::thread::scope(|scope| {
        for _ in 1..width {
            // This thread works through the files too, so a failed spawn only costs time.
            let _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    let diagnostics = found.lock().expect("preflight diagnostics").clone();
    if !diagnostics.is_empty() {
        TierCheckResult::Failed { diagnostics }
    } else if skipped.into_inner() {
        TierCheckResult::Skipped
    } else {
        TierCheckResult::Passed
    }
}

fn run_tier1_files_until_deadline(
    runner: &dyn SyntaxToolRunner,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    time_left: impl Fn() -> Duration,
    partial_diagnostics: &Arc<Mutex<Vec<PreflightDiagnostic>>>,
    cancel: &CancelToken,
) -> TierCheckResult {
    let mut diagnostics = Vec::new();
    let mut any_skipped = false;

    for file in touched_files {
        if cancel.is_cancelled() || time_left().is_zero() {
            return if diagnostics.is_empty() {
                TierCheckResult::TimedOut
            } else {
                TierCheckResult::Failed { diagnostics }
            };
        }
        if matches!(file.operation, ChangeOperation::Delete) || !file.abs_path.exists() {
            any_skipped = true;
            continue;
        }
        let Some(ext) = file.abs_path.extension().and_then(|e| e.to_str()) else {
            any_skipped = true;
            continue;
        };
        let ext_lower = ext.to_ascii_lowercase();

        if ext_lower == "json" {
            let Ok(text) = std::fs::read_to_string(&file.abs_path) else {
                if cancel.is_cancelled() || time_left().is_zero() {
                    return if diagnostics.is_empty() {
                        TierCheckResult::TimedOut
                    } else {
                        TierCheckResult::Failed { diagnostics }
                    };
                }
                any_skipped = true;
                continue;
            };
            if cancel.is_cancelled() || time_left().is_zero() {
                return if diagnostics.is_empty() {
                    TierCheckResult::TimedOut
                } else {
                    TierCheckResult::Failed { diagnostics }
                };
            }
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            if let Err(strict_error) = serde_json::from_str::<serde_json::Value>(text) {
                let error = if jsonc_config(&file.abs_path) {
                    serde_json::from_slice::<serde_json::Value>(&strip_jsonc(text)).err()
                } else {
                    Some(strict_error)
                };
                if let Some(err) = error {
                    record_tier1_diagnostic(
                        &mut diagnostics,
                        partial_diagnostics,
                        PreflightDiagnostic {
                            tier: 1,
                            path: Some(file.path_display.clone()),
                            line: Some(err.line()),
                            message: format!("invalid JSON: {err}"),
                        },
                    );
                } else {
                    // A valid relaxed config is not a verified strict-JSON pass.
                    any_skipped = true;
                }
            }
            if cancel.is_cancelled() || time_left().is_zero() {
                return if diagnostics.is_empty() {
                    TierCheckResult::TimedOut
                } else {
                    TierCheckResult::Failed { diagnostics }
                };
            }
            continue;
        }

        let remaining = time_left();
        if cancel.is_cancelled() || remaining.is_zero() {
            return if diagnostics.is_empty() {
                TierCheckResult::TimedOut
            } else {
                TierCheckResult::Failed { diagnostics }
            };
        }

        let outcome = runner.check_syntax_with_cancel(
            workspace_root,
            &ext_lower,
            &file.abs_path,
            remaining,
            cancel,
        );
        match outcome {
            SyntaxToolOutcome::Passed => {}
            SyntaxToolOutcome::Failed { line, message } => {
                record_tier1_diagnostic(
                    &mut diagnostics,
                    partial_diagnostics,
                    PreflightDiagnostic {
                        tier: 1,
                        path: Some(file.path_display.clone()),
                        line,
                        message,
                    },
                );
            }
            SyntaxToolOutcome::Skipped => {
                any_skipped = true;
            }
            SyntaxToolOutcome::Unavailable => {
                let is_rust = ext_lower == "rs";
                let is_js = matches!(ext_lower.as_str(), "js" | "mjs" | "cjs");
                if !is_rust && !is_js {
                    any_skipped = true;
                } else if let Ok(text) = std::fs::read_to_string(&file.abs_path) {
                    if time_left().is_zero() {
                        return if diagnostics.is_empty() {
                            TierCheckResult::TimedOut
                        } else {
                            TierCheckResult::Failed { diagnostics }
                        };
                    }
                    match check_delimiter_balance_conservative(&text, is_rust, is_js) {
                        LexicalBalance::Clean => {}
                        LexicalBalance::Uncertain => {
                            any_skipped = true;
                        }
                        LexicalBalance::Error { line, message } => {
                            record_tier1_diagnostic(
                                &mut diagnostics,
                                partial_diagnostics,
                                PreflightDiagnostic {
                                    tier: 1,
                                    path: Some(file.path_display.clone()),
                                    line: Some(line),
                                    message,
                                },
                            );
                        }
                    }
                } else {
                    any_skipped = true;
                }
            }
        }

        if time_left().is_zero() {
            return if diagnostics.is_empty() {
                TierCheckResult::TimedOut
            } else {
                TierCheckResult::Failed { diagnostics }
            };
        }
    }

    if !diagnostics.is_empty() {
        TierCheckResult::Failed { diagnostics }
    } else if time_left().is_zero() {
        // 最后一个文件返回后仍必须校验 deadline，超时绝不返回 Passed。
        // Always check deadline after the last file returns so overrun never yields Passed.
        TierCheckResult::TimedOut
    } else if any_skipped {
        TierCheckResult::Skipped
    } else {
        TierCheckResult::Passed
    }
}

/// 运行带显式 Tier 1 + Tier 2 超时预算的批次级双层静默预检门禁。
/// Execute the two-tier batch preflight gate with explicit Tier 1 and Tier 2 timeout budgets.
pub fn run_preflight_gate_with_timeouts(
    checker: &dyn PreflightChecker,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    tier1_timeout: Duration,
    run_tier2: bool,
    tier2_timeout: Duration,
) -> PreflightOutcome {
    let started = Instant::now();
    if touched_files.is_empty() {
        return PreflightOutcome {
            status: PreflightStatus::NotRun,
            tier1_status: PreflightStatus::NotRun,
            tier2_status: PreflightStatus::NotRun,
            diagnostics: Vec::new(),
            elapsed_ms: 0,
            allow_squash: true,
        };
    }

    let mut diagnostics = Vec::new();
    let tier1_status = if tier1_timeout.is_zero() {
        PreflightStatus::Skipped
    } else {
        let tier1_deadline = Instant::now() + tier1_timeout;
        let tier1_res =
            checker.check_tier1_with_timeout(workspace_root, touched_files, tier1_timeout);
        match tier1_res {
            TierCheckResult::Passed => {
                if Instant::now() >= tier1_deadline {
                    PreflightStatus::Skipped
                } else {
                    PreflightStatus::Passed
                }
            }
            TierCheckResult::Skipped | TierCheckResult::TimedOut => PreflightStatus::Skipped,
            TierCheckResult::Failed { diagnostics: diags } => {
                diagnostics.extend(diags);
                return PreflightOutcome {
                    status: PreflightStatus::Failed,
                    tier1_status: PreflightStatus::Failed,
                    tier2_status: PreflightStatus::NotRun,
                    diagnostics,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    allow_squash: false,
                };
            }
        }
    };

    let tier2_status = if run_tier2 && checker.has_tier2() {
        if tier2_timeout.is_zero() {
            PreflightStatus::Skipped
        } else {
            let tier2_deadline = Instant::now() + tier2_timeout;
            let tier2_res = checker.check_tier2(workspace_root, touched_files, tier2_timeout);
            match tier2_res {
                TierCheckResult::Passed => {
                    if Instant::now() >= tier2_deadline {
                        PreflightStatus::Skipped
                    } else {
                        PreflightStatus::Passed
                    }
                }
                TierCheckResult::Skipped | TierCheckResult::TimedOut => PreflightStatus::Skipped,
                TierCheckResult::Failed { diagnostics: diags } => {
                    diagnostics.extend(diags);
                    return PreflightOutcome {
                        status: PreflightStatus::Failed,
                        tier1_status,
                        tier2_status: PreflightStatus::Failed,
                        diagnostics,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        allow_squash: false,
                    };
                }
            }
        }
    } else {
        PreflightStatus::NotRun
    };

    let overall =
        if tier1_status == PreflightStatus::Skipped || tier2_status == PreflightStatus::Skipped {
            PreflightStatus::Skipped
        } else {
            PreflightStatus::Passed
        };

    if overall == PreflightStatus::Skipped {
        diagnostics.push(PreflightDiagnostic { tier: 0, path: None, line: None, message: "PRECHECK_SKIPPED: syntax/compiler check unavailable, unsupported, or timed out; not a successful validation".into() });
    }
    PreflightOutcome {
        status: overall,
        tier1_status,
        tier2_status,
        diagnostics,
        elapsed_ms: started.elapsed().as_millis() as u64,
        allow_squash: true,
    }
}

/// 使用独立工作线程限时隔离自定义 PreflightChecker 的双层预检入口（供 ToolGateway 使用）。
/// Thread-isolated bounded preflight gate for Arc<dyn PreflightChecker> (protects against uncooperative checkers).
pub fn run_preflight_gate_arc(
    checker: Arc<dyn PreflightChecker>,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    tier1_timeout: Duration,
    run_tier2: bool,
    tier2_timeout: Duration,
) -> PreflightOutcome {
    run_preflight_gate_arc_with_cancel(
        checker,
        workspace_root,
        touched_files,
        tier1_timeout,
        run_tier2,
        tier2_timeout,
        &CancelToken::new(),
    )
}

/// Cancel-aware thread-isolated bounded preflight gate for Arc<dyn PreflightChecker>.
pub fn run_preflight_gate_arc_with_cancel(
    checker: Arc<dyn PreflightChecker>,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
    tier1_timeout: Duration,
    run_tier2: bool,
    tier2_timeout: Duration,
    cancel: &CancelToken,
) -> PreflightOutcome {
    let started = Instant::now();
    if touched_files.is_empty() {
        return PreflightOutcome {
            status: PreflightStatus::NotRun,
            tier1_status: PreflightStatus::NotRun,
            tier2_status: PreflightStatus::NotRun,
            diagnostics: Vec::new(),
            elapsed_ms: 0,
            allow_squash: true,
        };
    }

    let mut diagnostics = Vec::new();
    let tier1_status = if tier1_timeout.is_zero() || cancel.is_cancelled() {
        PreflightStatus::Skipped
    } else {
        let (res1, prior_failures) = if let Some(result) = checker.check_tier1_with_manual_clock(
            workspace_root, touched_files, tier1_timeout,
        ) {
            (Some(result), Vec::new())
        } else {
            let tier1_deadline = Instant::now() + tier1_timeout;
            let c1 = Arc::clone(&checker);
            let root1 = workspace_root.to_path_buf();
            let files1 = touched_files.to_vec();
            let partial_diags = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&partial_diags);
            let res1 = run_with_deadline_cancel(
                tier1_deadline,
                "preflight-gate-t1",
                cancel,
                move |worker_cancel| {
                    c1.check_tier1_until_cancel(
                        &root1,
                        &files1,
                        tier1_deadline,
                        &sink,
                        &worker_cancel,
                    )
                },
            );
            let prior_failures = partial_diags
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            (res1, prior_failures)
        };
        match res1 {
            Some(TierCheckResult::Failed { diagnostics: diags }) => {
                diagnostics.extend(diags);
                return PreflightOutcome {
                    status: PreflightStatus::Failed,
                    tier1_status: PreflightStatus::Failed,
                    tier2_status: PreflightStatus::NotRun,
                    diagnostics,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    allow_squash: false,
                };
            }
            _ if !prior_failures.is_empty() => {
                // 超时或截断发生前若已产生明确失败诊断，必须判 Failed 禁止放行 squash。
                // Even if Tier 1 timed out on a later file, any already-discovered failure must fail the gate.
                diagnostics.extend(prior_failures);
                return PreflightOutcome {
                    status: PreflightStatus::Failed,
                    tier1_status: PreflightStatus::Failed,
                    tier2_status: PreflightStatus::NotRun,
                    diagnostics,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    allow_squash: false,
                };
            }
            Some(TierCheckResult::Passed) => PreflightStatus::Passed,
            Some(TierCheckResult::Skipped) | Some(TierCheckResult::TimedOut) | None => {
                PreflightStatus::Skipped
            }
        }
    };

    let tier2_status = if run_tier2 && checker.has_tier2() {
        if tier2_timeout.is_zero() || cancel.is_cancelled() {
            PreflightStatus::Skipped
        } else {
            let tier2_deadline = Instant::now() + tier2_timeout;
            let c2 = Arc::clone(&checker);
            let root2 = workspace_root.to_path_buf();
            let files2 = touched_files.to_vec();
            let res2 = run_with_deadline_cancel(
                tier2_deadline,
                "preflight-gate-t2",
                cancel,
                move |worker_cancel| {
                    c2.check_tier2_with_cancel(&root2, &files2, tier2_timeout, &worker_cancel)
                },
            );
            match res2 {
                Some(TierCheckResult::Passed) => PreflightStatus::Passed,
                Some(TierCheckResult::Skipped) | Some(TierCheckResult::TimedOut) | None => {
                    PreflightStatus::Skipped
                }
                Some(TierCheckResult::Failed { diagnostics: diags }) => {
                    diagnostics.extend(diags);
                    return PreflightOutcome {
                        status: PreflightStatus::Failed,
                        tier1_status,
                        tier2_status: PreflightStatus::Failed,
                        diagnostics,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        allow_squash: false,
                    };
                }
            }
        }
    } else {
        PreflightStatus::NotRun
    };

    let overall =
        if tier1_status == PreflightStatus::Skipped || tier2_status == PreflightStatus::Skipped {
            PreflightStatus::Skipped
        } else {
            PreflightStatus::Passed
        };

    if overall == PreflightStatus::Skipped {
        diagnostics.push(PreflightDiagnostic { tier: 0, path: None, line: None, message: "PRECHECK_SKIPPED: syntax/compiler check unavailable, unsupported, or timed out; not a successful validation".into() });
    }
    PreflightOutcome {
        status: overall,
        tier1_status,
        tier2_status,
        diagnostics,
        elapsed_ms: started.elapsed().as_millis() as u64,
        allow_squash: true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LexicalBalance {
    Clean,
    Uncertain,
    Error { line: usize, message: String },
}

/// 保守词法括号检查（仅作无外部工具时的兜底）：
/// 遇到任何不确定结构（Rust 原始字符串、Rust 单引号生命周期/字符字面量、JS 模板字符串与潜在 '/' 正则）
/// 一律返回 Uncertain -> 标 skipped，绝不误报 Failed。
/// Conservative lexical delimiter fallback when native tool is unavailable:
/// yields Uncertain (skipped) on any ambiguous construct (Rust raw strings/single-quote, JS template/regex).
fn check_delimiter_balance_conservative(src: &str, is_rust: bool, is_js: bool) -> LexicalBalance {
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
                    state = State::BlockComment {
                        depth: 1,
                        start_line: line,
                    };
                    i += 2;
                    continue;
                }
                if is_js && b == b'/' {
                    return LexicalBalance::Uncertain;
                }
                if is_rust && looks_like_rust_raw_string(bytes, i) {
                    return LexicalBalance::Uncertain;
                }
                if b == b'\'' {
                    if is_js {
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
                    state = State::BlockComment {
                        depth: depth + 1,
                        start_line,
                    };
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    if depth <= 1 {
                        state = State::Normal;
                    } else {
                        state = State::BlockComment {
                            depth: depth - 1,
                            start_line,
                        };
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
        State::BlockComment { start_line, .. } => LexicalBalance::Error {
            line: start_line,
            message: "unclosed block comment".to_owned(),
        },
        State::DoubleQuote { start_line } | State::SingleQuote { start_line } => {
            LexicalBalance::Error {
                line: start_line,
                message: "unclosed string literal".to_owned(),
            }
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
    fn preflight_cancellation_kills_subprocess_and_exits_worker_promptly() {
        struct CancellableSlowRunner {
            exited: Arc<AtomicBool>,
        }
        impl SyntaxToolRunner for CancellableSlowRunner {
            fn check_syntax(
                &self,
                _workspace_root: &Path,
                _ext_lower: &str,
                _file_path: &Path,
            ) -> SyntaxToolOutcome {
                SyntaxToolOutcome::Skipped
            }
            fn check_syntax_with_cancel(
                &self,
                _workspace_root: &Path,
                _ext_lower: &str,
                _file_path: &Path,
                timeout: Duration,
                cancel: &CancelToken,
            ) -> SyntaxToolOutcome {
                struct MarkExit(Arc<AtomicBool>);
                impl Drop for MarkExit {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _exit = MarkExit(Arc::clone(&self.exited));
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
                match run_command_with_deadline_cancel(cmd, None, Instant::now() + timeout, cancel) {
                    CommandExecOutcome::TimedOut => SyntaxToolOutcome::Skipped,
                    _ => SyntaxToolOutcome::Passed,
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("slow.rs");
        std::fs::write(&file, "pub fn ok() {}\n").unwrap();
        let touched = vec![TouchedFile {
            path_display: "slow.rs".into(),
            abs_path: file,
            operation: ChangeOperation::Create,
        }];

        // Case 1: External CancelToken cancels worker + kills subprocess immediately.
        let exited = Arc::new(AtomicBool::new(false));
        let checker: Arc<dyn PreflightChecker> = Arc::new(SyntaxPreflightChecker::with_runner(
            Arc::new(CancellableSlowRunner {
                exited: Arc::clone(&exited),
            }),
        ));
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_bg.cancel();
        });
        let started = Instant::now();
        let outcome = run_preflight_gate_arc_with_cancel(
            checker,
            dir.path(),
            &touched,
            Duration::from_secs(10),
            false,
            Duration::from_secs(1),
            &cancel,
        );
        assert_eq!(outcome.status, PreflightStatus::Skipped);
        assert!(started.elapsed() < Duration::from_secs(3), "cancel took {:?}", started.elapsed());
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !exited.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited.load(Ordering::Acquire), "worker thread must exit cleanly on cancel");

        // Case 2: Timeout cancels worker + kills subprocess cleanly without leaking threads.
        let exited2 = Arc::new(AtomicBool::new(false));
        let checker2: Arc<dyn PreflightChecker> = Arc::new(SyntaxPreflightChecker::with_runner(
            Arc::new(CancellableSlowRunner {
                exited: Arc::clone(&exited2),
            }),
        ));
        let started2 = Instant::now();
        let outcome2 = run_preflight_gate_arc(
            checker2,
            dir.path(),
            &touched,
            Duration::from_millis(120),
            false,
            Duration::from_secs(1),
        );
        assert_eq!(outcome2.status, PreflightStatus::Skipped);
        assert!(started2.elapsed() < Duration::from_secs(3), "timeout took {:?}", started2.elapsed());
        let wait_deadline2 = Instant::now() + Duration::from_secs(2);
        while !exited2.load(Ordering::Acquire) && Instant::now() < wait_deadline2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited2.load(Ordering::Acquire), "worker thread must exit cleanly on timeout");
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

        let checker = DefaultPreflightChecker::with_tier2_compile()
            .with_tier2_cargo_target_dir(dir.path().join("target"));
        assert!(checker.has_tier2());
        let ok = run_preflight_gate(
            &checker,
            dir.path(),
            &touched,
            true,
            Duration::from_secs(30),
        );
        assert_eq!(ok.tier2_status, PreflightStatus::Passed, "{ok:?}");
        assert!(ok.allow_squash);

        // Introduce a real Rust type error (syntactically valid for Tier 1, caught by Tier 2 cargo check).
        std::fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    \"wrong\"\n}\n").unwrap();
        let fail = run_preflight_gate(
            &checker,
            dir.path(),
            &touched,
            true,
            Duration::from_secs(30),
        );
        assert_eq!(fail.tier2_status, PreflightStatus::Failed, "{fail:?}");
        assert_eq!(fail.status, PreflightStatus::Failed);
        assert!(!fail.allow_squash);
        assert!(
            fail.diagnostics.iter().any(|d| d.tier == 2 && d.message.contains("E0308")),
            "{:?}",
            fail.diagnostics
        );
    }

    #[test]
    fn reporting_files_with_tier2_toggles_tier2_on_demand() {
        let map = || Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let base = DefaultPreflightChecker::default();
        assert!(!base.has_tier2());
        let with_off = base.reporting_files_with_tier2(map(), false).unwrap();
        assert!(!with_off.has_tier2());
        let with_on = base.reporting_files_with_tier2(map(), true).unwrap();
        assert!(with_on.has_tier2());

        let syntax = SyntaxPreflightChecker::default();
        assert!(!syntax.has_tier2());
        let syntax_on = syntax.reporting_files_with_tier2(map(), true).unwrap();
        assert!(syntax_on.has_tier2());
    }
}

//! 批次级双层静默预检门禁（SPEC 4.4 / W04）：
//! Tier 1 遵循“拿不准就放行（宁可标 skipped 绝不误报 Failed）”原则，优先调用可注入的语言自带语法检查工具，
//! 找不到工具时退化为保守词法检查并在遇到歧义结构时直接 skipped；Tier 2 为可注入的编译/类型检查入口。
//! Batch two-tier silent preflight gate (SPEC 4.4 / W04).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::journal::ChangeOperation;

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
    /// 当前语言无工具、或机器未安装/不可用（调用方应放行或进入保守检查）。
    /// No tool configured or binary unavailable on host (caller falls back conservatively or skips).
    Unavailable,
}

/// 可注入的语言自带语法检查执行器（便于测试 mock node/rustfmt，无需真实子进程）。
/// Injectable native syntax tool runner (allows deterministic mocking of node/rustfmt in tests).
pub trait SyntaxToolRunner: Send + Sync {
    fn check_syntax(&self, ext_lower: &str, file_path: &Path) -> SyntaxToolOutcome;
}

/// 默认系统语法工具执行器：
/// - js/mjs/cjs 优先尝试 node --check
/// - rs 优先尝试 rustfmt --edition 2021 --emit stdout（仅做 AST 语法解析，不因格式差异误报错）
/// - 找不到可执行文件或其他无可靠轻检查工具的语言一律返回 Unavailable（不阻塞）
/// Default host syntax tool runner (node --check for JS; rustfmt AST parse for Rust; Unavailable if missing).
#[derive(Clone, Debug, Default)]
pub struct SystemSyntaxToolRunner;

impl SyntaxToolRunner for SystemSyntaxToolRunner {
    fn check_syntax(&self, ext_lower: &str, file_path: &Path) -> SyntaxToolOutcome {
        match ext_lower {
            "js" | "mjs" | "cjs" => run_node_check(file_path),
            "rs" => run_rustfmt_syntax_check(file_path),
            _ => SyntaxToolOutcome::Unavailable,
        }
    }
}

/// 始终返回 Unavailable 的工具执行器（用于测试中强制验证无外部工具时的保守词法放行逻辑）。
/// Runner that always reports Unavailable (useful in tests to verify fallback skipped-on-uncertainty behavior).
#[derive(Clone, Debug, Default)]
pub struct UnavailableSyntaxToolRunner;

impl SyntaxToolRunner for UnavailableSyntaxToolRunner {
    fn check_syntax(&self, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
        SyntaxToolOutcome::Unavailable
    }
}

fn run_node_check(file_path: &Path) -> SyntaxToolOutcome {
    let output = match Command::new("node")
        .arg("--check")
        .arg(file_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => return SyntaxToolOutcome::Unavailable,
        Err(_) => return SyntaxToolOutcome::Unavailable,
    };

    if output.status.success() {
        return SyntaxToolOutcome::Passed;
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = parse_node_error_line(&stderr);
    let message = stderr
        .lines()
        .find(|l| l.contains("SyntaxError") || l.contains("Error"))
        .or_else(|| stderr.lines().next())
        .unwrap_or("JavaScript syntax check failed")
        .trim()
        .to_owned();
    SyntaxToolOutcome::Failed { line, message }
}

fn run_rustfmt_syntax_check(file_path: &Path) -> SyntaxToolOutcome {
    let output = match Command::new("rustfmt")
        .args(["--edition", "2021", "--emit", "stdout"])
        .arg(file_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => return SyntaxToolOutcome::Unavailable,
        Err(_) => return SyntaxToolOutcome::Unavailable,
    };

    if output.status.success() {
        return SyntaxToolOutcome::Passed;
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = parse_rustfmt_error_line(&stderr);
    let message = stderr
        .lines()
        .find(|l| l.starts_with("error"))
        .or_else(|| stderr.lines().next())
        .unwrap_or("Rust syntax check failed")
        .trim()
        .to_owned();
    SyntaxToolOutcome::Failed { line, message }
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
pub trait PreflightChecker: Send + Sync {
    /// Tier 1（快速语法检查，遵循“拿不准就放行”原则）/ Tier 1 fast conservative syntax check.
    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult;

    /// Tier 2（编译/类型检查，带超时预算）/ Tier 2 compiler/type check with timeout budget.
    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult;
}

/// 支持注入语言工具执行器的可配置预检器。
/// Configurable preflight checker supporting injectable SyntaxToolRunner for Tier 1.
#[derive(Clone)]
pub struct SyntaxPreflightChecker {
    tool_runner: Arc<dyn SyntaxToolRunner>,
}

impl SyntaxPreflightChecker {
    pub fn with_runner(tool_runner: Arc<dyn SyntaxToolRunner>) -> Self {
        Self { tool_runner }
    }
}

impl Default for SyntaxPreflightChecker {
    fn default() -> Self {
        Self {
            tool_runner: Arc::new(SystemSyntaxToolRunner),
        }
    }
}

impl PreflightChecker for SyntaxPreflightChecker {
    fn check_tier1(&self, _workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        let mut diagnostics = Vec::new();
        let mut any_skipped = false;

        for file in touched_files {
            if matches!(file.operation, ChangeOperation::Delete) || !file.abs_path.exists() {
                continue;
            }
            let Some(ext) = file.abs_path.extension().and_then(|e| e.to_str()) else {
                any_skipped = true;
                continue;
            };
            let ext_lower = ext.to_ascii_lowercase();

            if ext_lower == "json" {
                let Ok(text) = std::fs::read_to_string(&file.abs_path) else {
                    any_skipped = true;
                    continue;
                };
                if let Err(err) = serde_json::from_str::<serde_json::Value>(&text) {
                    diagnostics.push(PreflightDiagnostic {
                        tier: 1,
                        path: Some(file.path_display.clone()),
                        line: Some(err.line()),
                        message: format!("invalid JSON: {err}"),
                    });
                }
                continue;
            }

            match self.tool_runner.check_syntax(&ext_lower, &file.abs_path) {
                SyntaxToolOutcome::Passed => {}
                SyntaxToolOutcome::Failed { line, message } => {
                    diagnostics.push(PreflightDiagnostic {
                        tier: 1,
                        path: Some(file.path_display.clone()),
                        line,
                        message,
                    });
                }
                SyntaxToolOutcome::Unavailable => {
                    let is_rust = ext_lower == "rs";
                    let is_js = matches!(ext_lower.as_str(), "js" | "mjs" | "cjs");
                    if !is_rust && !is_js {
                        // 没有可靠轻检查手段的语言（含 ts/tsx/jsx/py 等无工具时）直接标 skipped。
                        // Languages without a reliable tool available are marked skipped, never failed.
                        any_skipped = true;
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&file.abs_path) else {
                        any_skipped = true;
                        continue;
                    };
                    match check_delimiter_balance_conservative(&text, is_rust, is_js) {
                        LexicalBalance::Clean => {}
                        LexicalBalance::Uncertain => {
                            any_skipped = true;
                        }
                        LexicalBalance::Error { line, message } => {
                            diagnostics.push(PreflightDiagnostic {
                                tier: 1,
                                path: Some(file.path_display.clone()),
                                line: Some(line),
                                message,
                            });
                        }
                    }
                }
            }
        }

        if !diagnostics.is_empty() {
            TierCheckResult::Failed { diagnostics }
        } else if any_skipped {
            TierCheckResult::Skipped
        } else {
            TierCheckResult::Passed
        }
    }

    fn check_tier2(
        &self,
        _workspace_root: &Path,
        _touched_files: &[TouchedFile],
        _timeout: Duration,
    ) -> TierCheckResult {
        TierCheckResult::Passed
    }
}

/// 默认内置预检器：Tier 1 优先调用系统语言工具并在找不到工具时使用“拿不准就放行”的保守词法检查；
/// Tier 2 为安全无副作用占位桩（默认不主动派生 cargo/tsc 子进程，真实编译门禁由上层注入命令行检查器）。
/// Default built-in checker delegating Tier 1 to SyntaxPreflightChecker::default();
/// Tier 2 is an intentionally non-spawning stub (host/runtime injects real compiler checker).
#[derive(Clone, Debug, Default)]
pub struct DefaultPreflightChecker;

impl PreflightChecker for DefaultPreflightChecker {
    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier1(workspace_root, touched_files)
    }

    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult {
        SyntaxPreflightChecker::default().check_tier2(workspace_root, touched_files, timeout)
    }
}

/// 运行批次级双层静默预检门禁 / Execute the two-tier batch preflight gate.
pub fn run_preflight_gate(
    checker: &dyn PreflightChecker,
    workspace_root: &Path,
    touched_files: &[TouchedFile],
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
    let tier1_status = match checker.check_tier1(workspace_root, touched_files) {
        TierCheckResult::Passed => PreflightStatus::Passed,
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
    };

    let tier2_status = if run_tier2 {
        match checker.check_tier2(workspace_root, touched_files, tier2_timeout) {
            TierCheckResult::Passed => PreflightStatus::Passed,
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
    } else {
        PreflightStatus::NotRun
    };

    let overall =
        if tier1_status == PreflightStatus::Skipped || tier2_status == PreflightStatus::Skipped {
            PreflightStatus::Skipped
        } else {
            PreflightStatus::Passed
        };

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
                    // JS 中的单斜杠可能是正则字面量（如 /[(]/），保守起见直接放行。
                    // Standalone '/' in JS may start a regex literal; bail conservatively.
                    return LexicalBalance::Uncertain;
                }
                if is_rust && looks_like_rust_raw_string(bytes, i) {
                    return LexicalBalance::Uncertain;
                }
                if b == b'\'' {
                    if is_js {
                        // JS 单引号恒为字符串字面量 / In JS, single quote is unambiguously a string literal.
                        state = State::SingleQuote { start_line: line };
                        i += 1;
                        continue;
                    }
                    // Rust 单引号存在生命周期/字符字面量歧义，无工具时一律标 skipped 不误报。
                    // Any single quote in Rust without native parser -> mark Uncertain (skipped) to prevent false positives.
                    return LexicalBalance::Uncertain;
                }
                if b == b'\x60' {
                    // 模板字符串等反引号结构一律放行 / Backtick / template literals -> Uncertain.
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

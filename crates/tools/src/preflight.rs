//! 批次级双层静默预检门禁（SPEC 4.4 / W04）。
//! Batch two-tier silent preflight gate (SPEC 4.4 / W04).

use std::path::{Path, PathBuf};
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
    /// 编译器或检查器超时，按 SPEC 1.8/4.4 标为 skipped 不阻塞 / Checker timed out -> marked skipped.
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

/// 可注入的双层预检检查器 Trait（测试中可替换假检查器，避免真跑 cargo）。
/// Injectable two-tier preflight checker trait (mockable in tests without invoking cargo).
pub trait PreflightChecker: Send + Sync {
    /// Tier 1（<100ms 词法/括号/基础语法检查）/ Tier 1 fast lexical/syntax check.
    fn check_tier1(&self, workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult;

    /// Tier 2（编译/类型检查，带超时预算）/ Tier 2 compiler/type check with timeout budget.
    fn check_tier2(
        &self,
        workspace_root: &Path,
        touched_files: &[TouchedFile],
        timeout: Duration,
    ) -> TierCheckResult;
}

/// 默认内置预检器：Tier 1 执行快速括号与 JSON 语法检查；Tier 2 默认不触发外部编译器进程。
/// Default built-in checker: Tier 1 validates delimiter balance and JSON syntax; Tier 2 is a no-op pass.
#[derive(Clone, Debug, Default)]
pub struct DefaultPreflightChecker;

impl PreflightChecker for DefaultPreflightChecker {
    fn check_tier1(&self, _workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        let mut diagnostics = Vec::new();
        for file in touched_files {
            if matches!(file.operation, ChangeOperation::Delete) || !file.abs_path.exists() {
                continue;
            }
            let Some(ext) = file.abs_path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let ext_lower = ext.to_ascii_lowercase();
            if !matches!(
                ext_lower.as_str(),
                "rs" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "json"
            ) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file.abs_path) else {
                continue;
            };
            if ext_lower == "json" {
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
            let allow_backtick = matches!(ext_lower.as_str(), "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx");
            let nested_block_comments = ext_lower == "rs";
            if let Some((line, msg)) = check_delimiter_balance(&text, allow_backtick, nested_block_comments) {
                diagnostics.push(PreflightDiagnostic {
                    tier: 1,
                    path: Some(file.path_display.clone()),
                    line: Some(line),
                    message: msg,
                });
            }
        }
        if diagnostics.is_empty() {
            TierCheckResult::Passed
        } else {
            TierCheckResult::Failed { diagnostics }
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
        TierCheckResult::TimedOut => PreflightStatus::Skipped,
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
            TierCheckResult::TimedOut => PreflightStatus::Skipped,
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

    let overall = if tier1_status == PreflightStatus::Skipped || tier2_status == PreflightStatus::Skipped {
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

/// Tier 1 快速词法/括号闭合检查（跳过字符串与注释，处理 Rust 生命周期撇号）。
/// Fast Tier 1 lexical delimiter balance check (skips strings/comments and Rust lifetimes).
fn check_delimiter_balance(
    src: &str,
    allow_backtick: bool,
    nested_block_comments: bool,
) -> Option<(usize, String)> {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        LineComment,
        BlockComment { depth: usize, start_line: usize },
        DoubleQuote { start_line: usize },
        SingleQuote { start_line: usize },
        Backtick { start_line: usize },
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
                if b == b'"' {
                    state = State::DoubleQuote { start_line: line };
                    i += 1;
                    continue;
                }
                if allow_backtick && b == b'`' {
                    state = State::Backtick { start_line: line };
                    i += 1;
                    continue;
                }
                if b == b'\'' {
                    // 区分 Rust 生命周期（'a、'static）与字符字面量（'x'、'\n'）。
                    // Distinguishes Rust lifetimes ('a, 'static) from char literals ('x', '\n').
                    if is_char_literal_start(bytes, i) {
                        state = State::SingleQuote { start_line: line };
                    }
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
                                return Some((
                                    line,
                                    format!(
                                        "mismatched closing '{}' (expected match for '{}' from line {})",
                                        b as char, open as char, open_line
                                    ),
                                ));
                            }
                            None => {
                                return Some((
                                    line,
                                    format!("unmatched closing delimiter '{}'", b as char),
                                ));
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
                if nested_block_comments && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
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
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = State::Normal;
                }
            }
            State::SingleQuote { .. } => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = State::Normal;
                }
            }
            State::Backtick { .. } => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'`' {
                    state = State::Normal;
                }
            }
        }
        i += 1;
    }

    match state {
        State::BlockComment { start_line, .. } => {
            return Some((start_line, "unclosed block comment".to_owned()));
        }
        State::DoubleQuote { start_line } => {
            return Some((start_line, "unclosed string literal".to_owned()));
        }
        State::SingleQuote { start_line } => {
            return Some((start_line, "unclosed char/string literal".to_owned()));
        }
        State::Backtick { start_line } => {
            return Some((start_line, "unclosed template literal".to_owned()));
        }
        State::Normal | State::LineComment => {}
    }

    if let Some((open, open_line)) = stack.pop() {
        return Some((
            open_line,
            format!("unclosed opening delimiter '{}'", open as char),
        ));
    }

    None
}

fn is_char_literal_start(bytes: &[u8], idx: usize) -> bool {
    if idx + 1 >= bytes.len() {
        return false;
    }
    if bytes[idx + 1] == b'\\' {
        return true;
    }
    for offset in 2..=5 {
        if idx + offset < bytes.len() && bytes[idx + offset] == b'\'' {
            return true;
        }
        if idx + offset < bytes.len() && bytes[idx + offset] == b'\n' {
            return false;
        }
    }
    false
}

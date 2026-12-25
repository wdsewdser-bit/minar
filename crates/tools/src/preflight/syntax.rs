//! The syntax of one file, checked by the tool of its language: rustfmt, node or python.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::command::{run_command_until, CommandExecOutcome};
use super::dirs_up_to_root;
use crate::jobs::CancelToken;

pub(crate) const DEFAULT_SYNTAX_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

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

/// The syntax tools of this machine: `node --check`, `rustfmt`, Python, and the TypeScript parser of Node.
///
/// Only a SyntaxError of node is a failure. A .js file without a `type` in the nearest package.json is parsed as
/// CommonJS first and then as a module.
#[derive(Clone, Debug)]
pub(crate) struct SystemSyntaxToolRunner;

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

/// Classify node --check stderr: Failed only on explicit SyntaxError; otherwise Skipped.
pub(crate) fn classify_node_output(status_success: bool, stderr: &str) -> SyntaxToolOutcome {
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

fn parse_node_error_line(stderr: &str) -> Option<usize> {
    let first = stderr.lines().next()?.trim();
    let (_, tail) = first.rsplit_once(':')?;
    tail.trim().parse::<usize>().ok()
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

/// Classify rustfmt stderr: Failed only on clear parser syntax errors; otherwise Skipped.
pub(crate) fn classify_rustfmt_output(status_success: bool, stderr: &str) -> SyntaxToolOutcome {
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

/// The Rust edition of the nearest Cargo.toml that names one, else 2021.
pub(crate) fn detect_rust_edition(workspace_root: &Path, file: &Path) -> String {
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
pub(crate) fn safe_cli_path_arg(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with('-') {
        PathBuf::from(format!("./{s}"))
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests;

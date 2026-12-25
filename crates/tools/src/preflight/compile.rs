//! Compiles the crates and the TypeScript projects of a batch and reads their errors.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::command::{run_command_until, CommandExecOutcome};
use super::{dirs_up_to_root, PreflightDiagnostic, TierCheckResult, TierLimit, TouchedFile};

/// Compiles the crates and the TypeScript projects that the files belong to.
pub(super) fn compile_touched(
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

fn resolve_tsc_program(tsconfig_dir: &Path, workspace_root: &Path) -> PathBuf {
    let names: &[&str] = if cfg!(windows) { &["tsc.cmd", "tsc"] } else { &["tsc"] };
    [tsconfig_dir, workspace_root]
        .iter()
        .flat_map(|dir| names.iter().map(|name| dir.join("node_modules").join(".bin").join(name)))
        .find(|local| local.is_file())
        .unwrap_or_else(|| PathBuf::from("tsc"))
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
pub(crate) fn parse_cargo_short_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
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
pub(crate) fn parse_tsc_diagnostics(output: &str) -> Vec<PreflightDiagnostic> {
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

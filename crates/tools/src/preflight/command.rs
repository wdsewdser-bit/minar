//! Runs an external program that checks something, until a deadline.

use std::io::ErrorKind;
use std::process::{Command, ExitStatus};
use std::time::Instant;

use crate::jobs::CancelToken;
use crate::process_tree::{run_command_in_job, ProcessTreeRunConfig, ProcessTreeStatus};

/// How an external program ended.
#[derive(Clone, Debug)]
pub(crate) enum CommandExecOutcome {
    Completed { status: ExitStatus, stdout: String, stderr: String },
    NotFound,
    TimedOut,
    SpawnFailed,
}

/// Runs an external program until `deadline`. Its end is also the end of every process that it started.
pub(crate) fn run_command_until(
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

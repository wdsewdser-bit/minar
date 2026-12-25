//! Short calls of the installed command line programs.

use std::time::Duration;

pub(super) const CLI_PROBE_TIMEOUT: &str = "The CLI check timed out; check the installation and the login";

/// The program did not answer in time, which says nothing about its state.
pub(super) fn timed_out(reason: &str) -> bool {
    reason.starts_with(CLI_PROBE_TIMEOUT)
}

pub(super) struct CliProbeOutput {
    pub(super) status: std::process::ExitStatus,
    pub(super) stdout: Vec<u8>,
}

pub(super) async fn probe_cli(command: std::process::Command, timeout: Duration) -> Result<CliProbeOutput, String> {
    // The blocking supervisor owns the deadline, process tree and wait; timing out
    // the JoinHandle would leave the subprocess running.
    let outcome = tokio::task::spawn_blocking(move || {
        let config = harness_tools::ProcessTreeRunConfig { timeout, ..Default::default() };
        harness_tools::run_command_in_job(command, config, &harness_tools::CancelToken::new(), None)
    })
    .await
    .map_err(|_| "The CLI check could not run")?
    .map_err(|_| "The CLI could not be started")?;
    if outcome.cleanup_incomplete {
        let reason = if outcome.status == harness_tools::ProcessTreeStatus::TimedOut {
            CLI_PROBE_TIMEOUT
        } else {
            "The CLI check failed"
        };
        return Err(format!("{reason}; it is not confirmed that all its processes have ended"));
    }
    let status = outcome.exit_status.ok_or(CLI_PROBE_TIMEOUT)?;
    Ok(CliProbeOutput { status, stdout: outcome.stdout.text.into_bytes() })
}

pub(super) async fn cli(
    program: &str,
    args: &[&str],
    channel: crate::ClaudeChannel,
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = harness_process::command("cmd.exe");
        c.args(["/D", "/C", program]);
        c
    } else {
        harness_process::command(program)
    };
    if channel == crate::ClaudeChannel::SdkHarness {
        cmd.env("CLAUDE_CODE_ENTRYPOINT", "harness");
    }
    cmd.args(args);
    let out = probe_cli(cmd, timeout).await?;
    if !out.status.success() {
        return Err(format!("{program} is not logged in, or the command failed; run {program} auth login"));
    }
    String::from_utf8(out.stdout).map_err(|_| "The output of the CLI is not UTF-8".into())
}

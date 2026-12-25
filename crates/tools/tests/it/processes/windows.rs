//! What only Windows does: job objects, suspended processes, and its two shells.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_tools::{
    BashOptions, BashShell, DaemonStartOptions, ExecStatus, JobAssigner, JobObject, JobState, ProcessControlHooks,
    ThreadResumer, ToolsError,
};
use harness_types::events::DaemonState;
use serde_json::Value;

use super::support::{ends, limited, Commands};

struct NoJob;

impl JobAssigner for NoJob {
    fn assign_process(&self, _: &JobObject, _: usize, _: u32) -> io::Result<()> {
        Err(io::Error::other("no job for this one"))
    }
}

/// A process that is in a job already may be refused another one.
pub(super) fn without_a_job() -> ProcessControlHooks {
    ProcessControlHooks { job_assigner: Arc::new(NoJob), ..ProcessControlHooks::default() }
}

#[test]
fn without_a_job_the_tree_ends_by_the_list_of_processes_and_the_result_says_so() {
    const TOLD: [&str; 3] = ["ToolHelp", "no job for this one", "detached descendants could not be tracked"];
    let mut commands = Commands::new();
    let mut results = Vec::new();
    // Without any time for it, a thread in the background does the cleaning up.
    for cleanup_timeout in [None, Some(Duration::ZERO)] {
        let (clock, options) = limited(60_000);
        let hooks = ProcessControlHooks { clock: clock.clone(), ..without_a_job() };
        let options = BashOptions { hooks, cleanup_timeout, ..options };
        let (cut, second) = commands.interrupted(options, || clock.advance_ms(60_000));
        assert_eq!(cut.status, ExecStatus::TimedOut);
        ends(second);
        results.push(cut);
    }
    let finished = BashOptions { hooks: without_a_job(), ..BashOptions::default() };
    let finished = commands.gateway.bash("echo finished", finished).unwrap();
    assert_eq!(finished.status, ExecStatus::Succeeded);
    results.push(finished);
    for result in results {
        assert!(result.cleanup_incomplete);
        assert!(TOLD.iter().all(|part| result.output.contains(part)), "{}", result.output);
        let meta = commands.store.get_blob(&result.output_meta_ref.unwrap().blake3).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&meta).unwrap()["cleanup_incomplete"], true);
    }

    std::fs::remove_file(commands.workspace.join("pid")).unwrap();
    let options = DaemonStartOptions { hooks: without_a_job(), ..DaemonStartOptions::default() };
    let started = commands.gateway.daemon_start("web", "node tree.cjs", options).unwrap();
    assert!(started.warnings.concat().contains("ToolHelp"), "{started:?}");
    let second = commands.second();
    let stopped = commands.gateway.daemon_stop("web").unwrap();
    assert!(stopped.state == DaemonState::Stopped && stopped.cleanup_incomplete, "{stopped:?}");
    let told = stopped.warnings.join("\n");
    assert!(TOLD.iter().all(|part| told.contains(part)), "{told}");
    ends(second);
}

/// Refuses to let a new process run, and notes which one it was.
#[derive(Default)]
struct NeverResumed(AtomicU32);

impl ThreadResumer for NeverResumed {
    fn resume_threads(&self, process: usize) -> io::Result<()> {
        let pid = unsafe { windows_sys::Win32::System::Threading::GetProcessId(process as _) };
        self.0.store(pid, Ordering::SeqCst);
        Err(io::Error::other("it stays suspended"))
    }
}

#[test]
fn a_process_that_cannot_be_resumed_never_runs_and_is_not_left_behind() {
    let mut commands = Commands::new();
    let resumer = Arc::new(NeverResumed::default());
    let hooks = ProcessControlHooks { thread_resumer: resumer.clone(), ..ProcessControlHooks::default() };
    let gone = || {
        let pid = resumer.0.swap(0, Ordering::SeqCst);
        assert_ne!(pid, 0);
        ends(pid);
    };
    let options = BashOptions { hooks: hooks.clone(), ..BashOptions::default() };
    let refused = commands.gateway.bash("echo ran> ran", options).unwrap_err();
    assert!(refused.to_string().contains("it stays suspended"), "{refused}");
    gone();
    assert_eq!(commands.gateway.jobs().list()[0].state, JobState::Failed);
    let options = DaemonStartOptions { hooks, ..DaemonStartOptions::default() };
    let refused = commands.gateway.daemon_start("web", "echo ran> ran", options).unwrap_err();
    assert!(refused.to_string().contains("it stays suspended"), "{refused}");
    gone();
    assert!(!commands.workspace.join("ran").exists());
    assert!(matches!(commands.gateway.daemons().status("web"), Err(ToolsError::DaemonNotFound { .. })));
    let next = commands.gateway.daemon_start("web", "echo next", DaemonStartOptions::default());
    assert!(next.is_ok(), "the name is free again: {next:?}");
}

#[test]
fn a_powershell_command_ends_with_the_exit_code_of_its_last_program() {
    let mut commands = Commands::new();
    let mut run = |command: &str| {
        commands.gateway.bash(command, BashOptions { shell: BashShell::PowerShell, ..Default::default() }).unwrap()
    };
    for (command, code) in [
        ("cmd /c exit 7", 7),
        ("cmd /c exit 7 # a comment", 7),
        ("cmd /c exit 7; 'fine again'", 0),
        ("Get-Item nothing-here", 1),
        ("exit 5", 5),
        // Fails where PowerShell 7 started the tests, as on the machines of GitHub, if its modules come first.
        ("New-Guid", 0),
    ] {
        assert_eq!(run(command).exit_code, Some(code), "{command}");
    }
    let strict = run("Set-StrictMode -Version Latest; Get-Item nothing-here");
    assert_eq!(strict.exit_code, Some(1));
    assert!(!strict.stderr.contains("LASTEXITCODE"), "{}", strict.stderr);
}

/// What a shell itself prints depends on the code page of the system. Only a Chinese one (936) has these characters.
#[test]
fn chinese_text_arrives_as_it_is_from_both_shells_and_from_python() {
    let page = std::process::Command::new("chcp.com").output().map(|out| out.stdout).unwrap_or_default();
    if !String::from_utf8_lossy(&page).contains("936") {
        eprintln!("skipped: the code page is not 936");
        return;
    }
    let mut commands = Commands::new();
    for (shell, command, stderr) in [
        (BashShell::Cmd, "echo 中文验收", ""),
        (BashShell::PowerShell, "Write-Output 中文验收", ""),
        (
            BashShell::Cmd,
            r#"python -c "import sys; print('中文验收'); print('中文错误', file=sys.stderr)""#,
            "中文错误",
        ),
    ] {
        let result = commands.gateway.bash(command, BashOptions { shell, ..Default::default() }).unwrap();
        assert_eq!((result.stdout.trim_end(), result.stderr.trim_end()), ("中文验收", stderr), "{result:?}");
        assert!(!result.stdout_lossy && !result.stderr_lossy);
    }
}

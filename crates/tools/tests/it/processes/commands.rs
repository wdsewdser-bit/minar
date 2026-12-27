//! Commands on every system.

use std::fs;
use std::thread;
use std::time::Duration;

use harness_tools::jobs::{JobExecution, JobOutputTail};
use harness_tools::{
    execute_bash, is_process_alive, BashOptions, BashShell, CancelToken, ExecStatus, JobKind, JobRegistry, JobState,
    ToolsError,
};
use harness_types::{HarnessFeatures, RejectionCode};
use serde_json::{json, Value};

use super::support::{ends, limited, Commands};

#[test]
fn the_end_of_a_command_ends_everything_it_has_started() {
    #[derive(Clone, Copy, Debug)]
    enum End {
        Time,
        Cancel,
    }
    use ExecStatus::{Cancelled, TimedOut};
    let shells = if cfg!(windows) { [BashShell::Cmd, BashShell::PowerShell] } else { [BashShell::Auto, BashShell::Sh] };
    let mut commands = Commands::new();
    commands.gateway.bootstrap_session().unwrap();
    for shell in shells {
        // When both come at the same moment, either of them may win.
        let both = [TimedOut, Cancelled].as_slice();
        for (order, expected) in [
            ([End::Time].as_slice(), [TimedOut].as_slice()),
            (&[End::Cancel], &[Cancelled]),
            (&[End::Time, End::Cancel], both),
            (&[End::Cancel, End::Time], both),
        ] {
            let (clock, options) = limited(60_000);
            let cancel = CancelToken::new();
            let options = BashOptions { shell, cancel: Some(cancel.clone()), ..options };
            let (result, second) = commands.interrupted(options, || {
                for end in order {
                    match end {
                        End::Time => clock.advance_ms(60_000),
                        End::Cancel => cancel.cancel(),
                    }
                }
            });
            assert!(expected.contains(&result.status), "{shell:?} {order:?}: {result:?}");
            let timed_out = result.status == TimedOut;
            assert_eq!((result.timed_out, result.cancelled, result.exit_code), (timed_out, !timed_out, None));
            let state = if timed_out { JobState::TimedOut } else { JobState::Cancelled };
            assert_eq!(commands.gateway.jobs().get(&result.job_id).unwrap().state, state);
            ends(second);
        }
    }
    assert!(!commands.dir.path().join("store/background-jobs").exists(), "nothing of them may run on");
}

/// Without a store there is no place to note a process for a later stop.
#[test]
fn what_a_finished_command_leaves_behind_runs_on_only_if_it_can_be_found_again() {
    for noted in [false, true] {
        let commands = Commands::new();
        let jobs = if noted { commands.gateway.jobs().clone() } else { JobRegistry::default() };
        let (options, features) = (BashOptions::default(), HarnessFeatures::default());
        let result = execute_bash(&commands.workspace, "node tree.cjs 3", options, &features, &jobs, None).unwrap();
        assert_eq!(result.exit_code, Some(3));
        let second = commands.second();
        if noted {
            assert!(is_process_alive(second));
        } else {
            ends(second);
        }
    }
}

#[cfg(unix)]
#[test]
fn a_command_that_a_signal_ended_fails_with_the_code_that_shells_give_it() {
    let mut commands = Commands::new();
    for (command, before) in
        [("kill -9 $$", "[bash exited with code 137 and no captured output]"), ("echo up; kill -9 $$", "up")]
    {
        let result = commands.bash(command);
        assert_eq!((result.status, result.exit_code), (ExecStatus::Failed, Some(137)));
        assert_eq!(result.output, format!("{before}\n[warning: the command was ended by signal: 9 (SIGKILL)]"));
    }
}

#[test]
fn a_cancelled_call_starts_nothing() {
    let mut commands = Commands::new();
    let cancel = CancelToken::new();
    cancel.cancel();
    let options = BashOptions { cancel: Some(cancel), ..BashOptions::default() };
    let result = commands.gateway.bash("echo started> started", options).unwrap();
    let nothing = "[bash cancelled with no captured output]";
    assert_eq!((result.status, result.output.as_str()), (ExecStatus::Cancelled, nothing));
    assert!(!result.cleanup_incomplete);
    assert_eq!(commands.gateway.jobs().get(&result.job_id).unwrap().pid, None);
    assert!(!commands.workspace.join("started").exists());
}

#[test]
fn cleaning_up_goes_on_in_the_background_when_its_time_is_over() {
    let mut commands = Commands::new();
    let (clock, options) = limited(60_000);
    let options = BashOptions { cleanup_timeout: Some(Duration::ZERO), ..options };
    let (result, second) = commands.interrupted(options, || clock.advance_ms(60_000));
    assert_eq!(result.status, ExecStatus::TimedOut);
    // Elsewhere the tree can be gone at once.
    assert!(result.cleanup_incomplete || !cfg!(windows), "{result:?}");
    assert_eq!(result.output.contains("cleanup incomplete"), result.cleanup_incomplete, "{result:?}");
    ends(second);
}

#[test]
fn a_command_moved_to_the_background_keeps_its_process_and_its_output() {
    let mut commands = Commands::new();
    let (_, session) = commands.gateway.bootstrap_session().unwrap();
    let run = "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,
        authorization_json,started_at_ms) VALUES('run',?1,1,'med','test','m','medium','succeeded','{}','{}',0)";
    commands.store.write_with(move |tx, _| Ok(tx.execute(run, [session.as_str()])?)).unwrap();
    let jobs = commands.gateway.jobs().clone();
    let token = CancelToken::new().with_job_execution(JobExecution::default());
    let id = jobs.register_bridge_job(JobKind::Exec, "tree".into(), token.clone(), "run");
    let tail = JobOutputTail::default();
    let cancel = Some(token.with_job_output(tail.clone(), Some(id.clone())));
    let options = BashOptions { timeout_ms: Some(60_000), cancel, ..BashOptions::default() };
    let result = thread::scope(|scope| {
        let command = scope.spawn(|| {
            let features = HarnessFeatures::default();
            execute_bash(&commands.workspace, "node tree.cjs", options, &features, &jobs, None).unwrap()
        });
        let second = commands.second();
        let pid = jobs.get(&id).unwrap().pid;
        let moved = jobs.promote(&id).unwrap();
        let runs_on =
            jobs.get(&id).unwrap().pid == pid && pid.is_some_and(is_process_alive) && is_process_alive(second);
        commands.stop();
        let result = command.join().unwrap();
        assert!(moved && runs_on);
        result
    });
    assert_eq!((result.job_id, result.status, result.stdout.as_str()), (id, ExecStatus::Succeeded, "up\ndown\n"));
    assert!(tail.summary().unwrap().contains("down"));
    assert_eq!(jobs.list().len(), 1);
}

#[test]
fn a_command_that_makes_no_sense_or_comes_while_a_file_is_written_is_refused() {
    let mut commands = Commands::new();
    let limit = |timeout_ms| BashOptions { timeout_ms, ..BashOptions::default() };
    for (command, options) in [("", limit(None)), (" \t ", limit(None)), ("echo hi", limit(Some(0)))] {
        let refused = commands.gateway.bash(command, options);
        assert!(matches!(refused, Err(ToolsError::InvalidArgument(_))), "{command:?}: {refused:?}");
    }
    let mut within = |cwd: &str| {
        let options = BashOptions { cwd: Some(cwd.into()), ..BashOptions::default() };
        commands.gateway.bash("echo hi", options).unwrap_err()
    };
    assert!(matches!(within("../outside"), ToolsError::PathEscape { .. }));
    assert!(matches!(within("missing"), ToolsError::NotFound { .. }));
    assert!(matches!(within(" "), ToolsError::InvalidArgument(_)));
    assert!(matches!(within("tree.cjs"), ToolsError::InvalidArgument(_)));
    let lock = commands.gateway.write_lock();
    let _held = lock.try_lock().unwrap();
    let refused = commands.gateway.bash("echo hi", BashOptions::default()).unwrap_err();
    assert_eq!(refused.rejection_code(), Some(RejectionCode::WorkspaceLocked));
}

#[test]
fn a_result_tells_what_is_missing_from_the_output_and_what_was_no_text() {
    let mut commands = Commands::new();
    let (_, session) = commands.gateway.bootstrap_session().unwrap();
    // Behind a character of several bytes a wrong byte is never read as one of an old code page.
    let program =
        "process.stdout.write(Buffer.from([0xe4, 0xb8, 0xad, 0xff, 0x0a])); process.stderr.write('e'.repeat(200));";
    fs::write(commands.workspace.join("bytes.cjs"), program).unwrap();
    let options = BashOptions { max_capture_bytes: Some(32), ..BashOptions::default() };
    let result = commands.gateway.bash("node bytes.cjs", options).unwrap();
    assert_eq!((result.stdout.as_str(), result.stdout_lossy, result.stdout_truncated), ("中\u{fffd}\n", true, false));
    assert!(!result.stderr_lossy && result.stderr_truncated && result.stderr.len() <= 32, "{result:?}");
    assert!(result.output.contains("(stdout_truncated=false, stderr_truncated=true)"), "{}", result.output);
    let events = commands.store.list_events(session.as_str(), 0, 100).unwrap();
    let ended = events.iter().rfind(|event| event.event_type == "job.changed").unwrap();
    assert_eq!(ended.payload_json["output_refs"], json!([result.output_ref, result.output_meta_ref]));
    let meta = commands.store.get_blob(&result.output_meta_ref.unwrap().blake3).unwrap().unwrap();
    let meta: Value = serde_json::from_slice(&meta).unwrap();
    let told = ["stdout_lossy", "stdout_truncated", "stderr_lossy", "stderr_truncated", "max_capture_bytes"];
    assert_eq!(json!(told.map(|name| &meta[name])), json!([true, false, false, true, 32]));

    // With no room at all only the note is left.
    let options = BashOptions { max_capture_bytes: Some(0), ..BashOptions::default() };
    let note = "[warning: output truncated at max_capture_bytes=0 (stdout_truncated=true, stderr_truncated=false)]";
    assert_eq!(commands.gateway.bash("echo short", options).unwrap().output, note);

    // Python writes UTF-8 to a pipe only when it is told to.
    let settings =
        if cfg!(windows) { "echo %PYTHONIOENCODING% %PYTHONUTF8%" } else { "echo $PYTHONIOENCODING $PYTHONUTF8" };
    let clean = commands.bash(settings);
    assert_eq!(clean.output, "utf-8 1");
    assert!(clean.output_ref.is_some() && clean.output_meta_ref.is_none(), "there is nothing to tell: {clean:?}");
    assert!(clean.evidence_handle.is_some());
}

#[test]
fn long_output_of_a_success_is_folded_unless_the_caller_wants_all_of_it() {
    let mut commands = Commands::new();
    commands.gateway.bootstrap_session().unwrap();
    let count = "node -e \"for(let i=1;i<=2000;i++)console.log(i)\"";
    for (compress_override, folded) in [(None, true), (Some(true), true), (Some(false), false)] {
        let options = BashOptions { compress_override, ..BashOptions::default() };
        let result = commands.gateway.bash(count, options).unwrap();
        assert_eq!(result.compressed, folded);
        assert_eq!(result.output.lines().any(|line| line == "1000"), !folded, "{}", result.output);
        assert!(
            result.output.starts_with("1\n2\n") && result.output.trim_end().ends_with("\n2000"),
            "{}",
            result.output
        );
        let way = format!(
            "stdout has the whole text, later h.evidence_slice({{handle: \"{}\"}})",
            result.evidence_handle.unwrap()
        );
        assert_eq!(result.output.contains(&way), folded, "{}", result.output);
        assert_eq!(result.stdout.lines().count(), 2000);
    }
}

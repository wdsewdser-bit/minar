//! W10 Golden Contract Tests: Windows Job Object process-tree isolation, preflight timeout,
//! h.daemon_start/logs/stop, feature-gated exit-0 folding, +-10-line error/stack extraction, and edge cases.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

use harness_store::{Store, StoreConfig};
use harness_tools::{
    is_process_alive, run_command_with_timeout_clock, spawn_tree_with_hooks, utf8_safe_split_index, BashOptions,
    BashShell, BatchOptions, CancelToken, CommandExecOutcome, DaemonLogsOptions, DaemonManager, DaemonStartOptions,
    ExecStatus, JobAssigner, JobObject, PreflightChecker, PreflightStatus, ProcessControlHooks, SyntaxPreflightChecker,
    SyntaxToolOutcome, SyntaxToolRunner, ThreadResumer, TierCheckResult, ToolGateway, ToolsError, TouchedFile,
};
use harness_types::events::DaemonState;
use harness_types::{HarnessFeatures, ManualClock, RejectionCode};
use serde_json::json;
use tempfile::TempDir;

#[cfg(windows)]
#[path = "support/windows_job_fixture.rs"]
mod windows_job_fixture;

#[test]
fn promoted_bash_keeps_the_original_process_and_captured_output() {
    use harness_tools::{
        execute_bash,
        jobs::{JobExecution, JobOutputTail},
        JobKind,
    };
    let fixture = TestFixture::new();
    let store = fixture.open_store();
    let mut gateway = ToolGateway::new(&fixture.workspace_root, store.clone(), HarnessFeatures::default());
    let (_, session) = gateway.bootstrap_session().unwrap();
    store.write_with(move |tx, _| {
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
            VALUES('test-run',?1,1,'med','test','m','medium','succeeded','{}','{}',0)", [session.as_str()])?;
        Ok(())
    }).unwrap();
    let jobs = gateway.jobs().clone();
    let token = CancelToken::new();
    let token = token.with_job_execution(JobExecution::default());
    let id = jobs.register_bridge_job(JobKind::Exec, "promote same executable".into(), token.clone(), "test-run");
    let tail = JobOutputTail::default();
    let (shell, cmd) = if cfg!(windows) {
        (
            BashShell::PowerShell,
            "Write-Output promotion-ready; Start-Sleep -Milliseconds 1800; Write-Output promotion-finished",
        )
    } else {
        (BashShell::Sh, "echo promotion-ready; sleep 2; echo promotion-finished")
    };
    std::thread::scope(|scope| {
        let opts = BashOptions {
            shell,
            timeout_ms: Some(20_000),
            cancel: Some(token.with_job_output(tail.clone(), Some(id.clone()))),
            ..Default::default()
        };
        let worker = scope.spawn(|| {
            execute_bash(&fixture.workspace_root, cmd, opts, &HarnessFeatures::default(), &jobs, None).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !tail.summary().is_some_and(|s| s.contains("promotion-ready")) {
            assert!(Instant::now() < deadline, "worker did not emit a progress line");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = jobs.get(&id).unwrap().pid.unwrap();
        assert!(is_process_alive(pid));
        assert!(jobs.promote(&id).unwrap());
        assert_eq!(jobs.get(&id).unwrap().pid, Some(pid));
        let finished = worker.join().unwrap();
        assert_eq!(finished.job_id, id);
        assert_eq!(finished.status, ExecStatus::Succeeded);
        assert!(tail.summary().unwrap().contains("promotion-finished"));
        assert_eq!(jobs.list().len(), 1);
    });
}

struct TestFixture {
    _temp: TempDir,
    workspace_root: PathBuf,
    store_root: PathBuf,
}

impl TestFixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("create temp dir");
        let workspace_root = temp.path().join("ws");
        let store_root = temp.path().join("store");
        fs::create_dir_all(&workspace_root).expect("create workspace");
        fs::create_dir_all(&store_root).expect("create store");
        Self { _temp: temp, workspace_root, store_root }
    }

    fn open_store(&self) -> Store {
        Store::open(StoreConfig::new(&self.store_root)).expect("open store")
    }
}

/// RAII test PID cleanup guard so even panicking tests never leak stray processes.
struct PidCleanupGuard(Vec<u32>);

impl PidCleanupGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, pid: u32) {
        if pid != 0 {
            self.0.push(pid);
        }
    }
}

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if is_process_alive(pid) {
                #[cfg(windows)]
                {
                    let _ = harness_process::command("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output();
                }
            }
        }
    }
}

fn wait_for_pid_file(path: &Path) -> u32 {
    find_pid_file(path).unwrap_or_else(|| panic!("timed out waiting for PID file {}", path.display()))
}

fn find_pid_file(path: &Path) -> Option<u32> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 {
                    return Some(pid);
                }
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

// PID publication is the readiness signal, not a deadline on child startup.
fn expire_after_ready(path: &Path, clock: &ManualClock, timeout_ms: i64, guard: &mut PidCleanupGuard) -> u32 {
    end_after_ready(path, guard, || clock.advance_ms(timeout_ms))
}

// Always calls `end` before failing an assertion so the scoped worker can exit.
fn end_after_ready(path: &Path, guard: &mut PidCleanupGuard, end: impl FnOnce()) -> u32 {
    let pid = find_pid_file(path);
    let was_alive = pid.is_some_and(|pid| {
        guard.track(pid);
        is_process_alive(pid)
    });
    end();
    let pid = pid.unwrap_or_else(|| panic!("fixture never published PID at {}", path.display()));
    assert!(was_alive, "grandchild {pid} was not alive before the end");
    pid
}

#[test]
#[cfg(windows)]
fn grandchild_process_killed_on_bash_timeout_cmd_and_powershell() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. A tree of three levels: cmd.exe -> child -> grandchild.
    // The test waits for the pid file of the grandchild and only then moves the clock past the 3500 ms, so a slow start
    // cannot mix with the limit.
    let gc_pid_file = fx.workspace_root.join("cmd_grandchild.pid");
    let cmd_str = windows_job_fixture::command(&gc_pid_file);
    let clock = Arc::new(ManualClock::new(1_000));
    let hooks = ProcessControlHooks { clock: clock.clone(), ..ProcessControlHooks::default() };

    let res = std::thread::scope(|s| {
        let h = s.spawn(|| {
            gw.bash(
                &cmd_str,
                BashOptions { timeout_ms: Some(3500), shell: BashShell::Cmd, hooks, ..BashOptions::default() },
            )
        });
        let gc_pid = expire_after_ready(&gc_pid_file, &clock, 3500, &mut guard);
        let res = h.join().expect("bash thread").expect("bash timeout should return Ok(BashResult)");
        (res, gc_pid)
    });
    let (res, gc_pid) = res;

    assert!(res.timed_out, "expected timed_out=true, got {res:?}");
    assert_eq!(res.status, ExecStatus::TimedOut);
    assert_eq!(res.exit_code, None);
    assert!(
        !is_process_alive(gc_pid),
        "grandchild PID {gc_pid} spawned via cmd->child->grandchild must be terminated after Job Object timeout"
    );

    // 2. The same with BashShell::PowerShell (powershell -> child -> grandchild).
    let ps_gc_pid_file = fx.workspace_root.join("ps_grandchild.pid");
    let ps_script = windows_job_fixture::ps_command(&ps_gc_pid_file);
    let clock2 = Arc::new(ManualClock::new(2_000));
    let hooks2 = ProcessControlHooks { clock: clock2.clone(), ..ProcessControlHooks::default() };
    let (res2, gc2_pid) = std::thread::scope(|s| {
        let h = s.spawn(|| {
            gw.bash(
                &ps_script,
                BashOptions {
                    timeout_ms: Some(3500),
                    shell: BashShell::PowerShell,
                    hooks: hooks2,
                    ..BashOptions::default()
                },
            )
        });
        let gc2_pid = expire_after_ready(&ps_gc_pid_file, &clock2, 3500, &mut guard);
        let res2 = h.join().expect("ps bash thread").expect("powershell bash timeout");
        (res2, gc2_pid)
    });
    assert!(res2.timed_out);
    assert!(!is_process_alive(gc2_pid), "powershell grandchild PID {gc2_pid} must be terminated on timeout");
}

#[test]
#[cfg(windows)]
fn preflight_timeout_kills_grandchild_process_tree_and_bounds_tier1() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();

    // 1. A timeout of run_command_with_timeout_clock kills the grandchild through the job object.
    let pf_gc_pid_file = fx.workspace_root.join("preflight_gc.pid");
    let mut cmd = harness_process::command("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &windows_job_fixture::ps_command(&pf_gc_pid_file)]);

    let clock = Arc::new(ManualClock::new(3_000));
    let (out, pf_gc_pid) = std::thread::scope(|s| {
        let clock_bg = clock.clone();
        let h = s.spawn(move || run_command_with_timeout_clock(cmd, None, Duration::from_millis(3500), clock_bg));
        let pf_gc_pid = expire_after_ready(&pf_gc_pid_file, &clock, 3500, &mut guard);
        (h.join().expect("preflight command thread"), pf_gc_pid)
    });
    assert!(matches!(out, CommandExecOutcome::TimedOut), "expected TimedOut, got {out:?}");
    assert!(
        !is_process_alive(pf_gc_pid),
        "preflight grandchild PID {pf_gc_pid} must be killed by Job Object on timeout"
    );

    // 2. The limit of the whole Tier 1 phase: several files that take too long together are cut off and count as Skipped.
    struct SlowRunner;
    impl SyntaxToolRunner for SlowRunner {
        fn check_syntax(&self, _workspace_root: &Path, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
            std::thread::sleep(Duration::from_millis(120));
            SyntaxToolOutcome::Passed
        }
    }

    let checker = Arc::new(SyntaxPreflightChecker::with_timeouts(Arc::new(SlowRunner), Duration::from_millis(150)));
    let mut files = Vec::new();
    for i in 0..40 {
        let p = fx.workspace_root.join(format!("f{i}.rs"));
        fs::write(&p, "pub fn ok() {}\n").expect("seed file");
        files.push(TouchedFile {
            path_display: format!("f{i}.rs"),
            abs_path: p,
            operation: harness_tools::ChangeOperation::Create,
        });
    }

    let t0 = Instant::now();
    let tier1 = checker.check_tier1_with_timeout(&fx.workspace_root, &files, Duration::from_millis(150));
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "Tier 1 must stop at its 150 ms budget, not check all 40 files (4.8 s): {elapsed:?}"
    );
    assert_eq!(tier1, TierCheckResult::TimedOut);

    // The same through ToolGateway::commit_batch with BatchOptions.tier1_timeout.
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures { enable_silent_preflight: true, ..Default::default() },
        checker,
    );
    gw.begin_batch(BatchOptions { tier1_timeout: Duration::from_millis(150), ..BatchOptions::default() })
        .expect("begin batch");
    // Up to four files are checked at once, so it takes a fifth to run past the budget.
    for name in ["a", "b", "c", "d", "e"] {
        gw.write(&format!("src/{name}.rs"), "pub fn ok() {}\n", Default::default()).expect("write file");
    }

    let report = gw.commit_batch().expect("commit batch");
    let pf = report.preflight.expect("preflight present");
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert!(report.squash_allowed);
}

#[test]
#[cfg(windows)]
fn cancel_and_timeout_race_kills_tree_cleanly() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. A token that is cancelled before the start: no process is started, the answer is Cancelled at once.
    let pre_cancel = CancelToken::new();
    pre_cancel.cancel();
    let pre_res = gw
        .bash("echo should_not_run", BashOptions { cancel: Some(pre_cancel), ..BashOptions::default() })
        .expect("pre-cancelled bash");
    assert_eq!(pre_res.status, ExecStatus::Cancelled);
    assert!(pre_res.cancelled);
    assert!(!pre_res.timed_out);
    assert!(pre_res.stdout.is_empty());

    // 2. A cancel and the timeout at the same moment, in both orders: no hang and no orphan.
    for round in 0..3 {
        let gc_file = fx.workspace_root.join(format!("race_gc_{round}.pid"));
        let cmd_str = windows_job_fixture::command(&gc_file);
        let cancel = CancelToken::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let hooks = ProcessControlHooks { clock: clock.clone(), ..ProcessControlHooks::default() };
        let options =
            BashOptions { timeout_ms: Some(2500), cancel: Some(cancel.clone()), hooks, ..BashOptions::default() };

        let (res, gc_pid) = std::thread::scope(|s| {
            let bash = s.spawn(|| gw.bash(&cmd_str, options));
            let gc_pid = end_after_ready(&gc_file, &mut guard, || {
                if round % 2 == 0 {
                    clock.advance_ms(2500);
                    cancel.cancel();
                } else {
                    cancel.cancel();
                    clock.advance_ms(2500);
                }
            });
            (bash.join().expect("bash thread").expect("bash race"), gc_pid)
        });

        assert!(
            matches!(res.status, ExecStatus::Cancelled | ExecStatus::TimedOut),
            "round {round}: expected Cancelled or TimedOut, got {:?}",
            res.status
        );
        assert!(res.cancelled || res.timed_out);
        assert!(
            !is_process_alive(gc_pid),
            "round {round}: grandchild PID {gc_pid} must be dead after cancel/timeout race"
        );
    }
}

#[test]
#[cfg(windows)]
fn daemon_lifecycle_duplicate_ring_buffer_missing_and_drop_cleanup() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    gw.bootstrap_session().expect("bootstrap session");

    // 1. Stop and logs of an unknown daemon -> DaemonNotFound.
    let stop_missing = gw.daemon_stop("no-such-daemon");
    assert!(
        matches!(stop_missing, Err(ToolsError::DaemonNotFound { .. })),
        "expected DaemonNotFound on stop, got {stop_missing:?}"
    );
    let logs_missing = gw.daemon_logs("no-such-daemon", DaemonLogsOptions::default());
    assert!(
        matches!(logs_missing, Err(ToolsError::DaemonNotFound { .. })),
        "expected DaemonNotFound on logs, got {logs_missing:?}"
    );

    // 2. A daemon with a grandchild: a second start of the name is refused and leaves the first alone; stop ends the tree.
    let gc_pid_file = fx.workspace_root.join("daemon_gc.pid");
    let daemon_cmd = format!("echo boot-ok && {}", windows_job_fixture::command(&gc_pid_file));
    let st = gw.daemon_start("web-dev", &daemon_cmd, DaemonStartOptions::default()).expect("start daemon");
    assert_eq!(st.state, DaemonState::Running);
    let parent_pid = st.pid.expect("daemon pid");
    guard.track(parent_pid);

    let gc_pid = wait_for_pid_file(&gc_pid_file);
    guard.track(gc_pid);
    assert!(is_process_alive(parent_pid));
    assert!(is_process_alive(gc_pid));

    // A second start of the name -> DaemonAlreadyRunning, the first pid still lives.
    let dup = gw.daemon_start("web-dev", "echo duplicate", DaemonStartOptions::default());
    assert!(matches!(dup, Err(ToolsError::DaemonAlreadyRunning { .. })), "expected DaemonAlreadyRunning, got {dup:?}");
    assert!(is_process_alive(parent_pid));
    assert!(is_process_alive(gc_pid));

    // Wait until boot-ok is in the log.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let logs = gw.daemon_logs("web-dev", DaemonLogsOptions { lines: Some(10) }).expect("daemon logs");
        if logs.text.contains("boot-ok") {
            break;
        }
        assert!(Instant::now() < deadline, "did not observe daemon boot-ok log");
        std::thread::sleep(Duration::from_millis(30));
    }

    let stopped = gw.daemon_stop("web-dev").expect("stop daemon");
    assert_eq!(stopped.state, DaemonState::Stopped);
    assert_eq!(stopped.pid, None);
    assert!(!is_process_alive(parent_pid));
    assert!(!is_process_alive(gc_pid));

    // After the stop the name is free again.
    let restarted =
        gw.daemon_start("web-dev", "echo restarted", DaemonStartOptions::default()).expect("restart stopped daemon id");
    assert_eq!(restarted.daemon_id.as_str(), "web-dev");
    let _ = gw.daemon_stop("web-dev");

    // 3. More lines than the ring buffer holds: of 45 lines the last 10 stay, and the others are counted.
    let flood_cmd = "for /L %i in (1,1,45) do @echo ring-line-%i";
    gw.daemon_start(
        "flood-svc",
        flood_cmd,
        DaemonStartOptions { max_log_lines: Some(10), ..DaemonStartOptions::default() },
    )
    .expect("start flood daemon");

    let flood_deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        let l = gw.daemon_logs("flood-svc", DaemonLogsOptions { lines: Some(50) }).expect("flood logs");
        if l.total_lines >= 45 {
            break l;
        }
        assert!(Instant::now() < flood_deadline, "flood logs only captured {} lines", l.total_lines);
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(logs.lines.len(), 10);
    assert_eq!(logs.total_lines, 45);
    assert_eq!(logs.dropped_lines, 35);
    assert!(logs.truncated);
    assert!(!logs.text.contains("ring-line-1\n"));
    assert!(logs.text.contains("ring-line-36"));
    assert!(logs.text.contains("ring-line-45"));
    let _ = gw.daemon_stop("flood-svc");

    // 4. A dropped ToolGateway leaves no orphan, even without daemon_stop.
    let drop_gc_file = fx.workspace_root.join("drop_gc.pid");
    let drop_cmd = windows_job_fixture::command(&drop_gc_file);
    let drop_st =
        gw.daemon_start("orphan-check", &drop_cmd, DaemonStartOptions::default()).expect("start orphan-check daemon");
    let drop_parent_pid = drop_st.pid.expect("drop daemon pid");
    guard.track(drop_parent_pid);
    let drop_gc_pid = wait_for_pid_file(&drop_gc_file);
    guard.track(drop_gc_pid);

    drop(gw);

    assert!(
        !is_process_alive(drop_parent_pid),
        "daemon parent PID {drop_parent_pid} must be dead after ToolGateway Drop"
    );
    assert!(
        !is_process_alive(drop_gc_pid),
        "daemon grandchild PID {drop_gc_pid} must be dead after ToolGateway Drop (no orphans)"
    );
}

#[cfg(windows)]
#[test]
fn a_powershell_command_ends_with_the_exit_code_of_its_last_program() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path().join("store"))).unwrap();
    let mut gw = ToolGateway::new(tmp.path(), store, HarnessFeatures::default());
    let mut run = |cmd: &str| gw.bash(cmd, BashOptions { shell: BashShell::PowerShell, ..Default::default() }).unwrap();
    for (cmd, code) in [
        ("cmd /c exit 7", 7),
        ("cmd /c exit 7 # a comment", 7),
        ("cmd /c exit 7; 'fine again'", 0),
        ("Get-Item nothing-here", 1),
        ("exit 5", 5),
    ] {
        assert_eq!(run(cmd).exit_code, Some(code), "{cmd}");
    }
    let strict = run("Set-StrictMode -Version Latest; Get-Item nothing-here");
    assert_eq!(strict.exit_code, Some(1));
    assert!(!strict.stderr.contains("LASTEXITCODE"), "{}", strict.stderr);
}

#[test]
#[cfg(windows)]
fn chinese_output_is_utf8_in_cmd_powershell_and_python_pipes() {
    // Console echo of CJK text through cmd/PowerShell depends on the OEM code page; the
    // supported deployment is a Simplified Chinese (936) locale. Skip on other locales (CI runners).
    let chcp = std::process::Command::new("chcp.com")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if !chcp.contains("936") {
        eprintln!("skipping: OEM code page is not 936 ({})", chcp.trim());
        return;
    }
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::vanilla_classic());
    for (shell, cmd) in [
        (BashShell::Cmd, "echo 中文验收"),
        (BashShell::PowerShell, "Write-Output 中文验收"),
        (BashShell::Cmd, r#"python -c "import sys; print('中文验收'); print('中文错误', file=sys.stderr)""#),
    ] {
        let result = gw.bash(cmd, BashOptions { shell, ..Default::default() }).unwrap();
        assert_eq!(
            result.status,
            ExecStatus::Succeeded,
            "shell={shell:?} exit={:?} duration_ms={} stdout={:?} stderr={:?} output={:?}",
            result.exit_code,
            result.duration_ms,
            result.stdout,
            result.stderr,
            result.output
        );
        assert!(result.stdout.contains("中文验收"), "{}", result.stdout);
        assert!(!result.stdout_lossy);
        if cmd.starts_with("python") {
            assert!(result.stderr.contains("中文错误"));
            assert!(!result.stderr_lossy);
        }
    }
}

#[test]
fn non_utf8_output_empty_command_compression_and_error_stack_extraction() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(), // enable_bash_compress = true
    );

    // 1. An empty command and wrong arguments are refused.
    assert!(matches!(gw.bash("", BashOptions::default()), Err(ToolsError::InvalidArgument(_))));
    assert!(matches!(gw.bash("   \t  ", BashOptions::default()), Err(ToolsError::InvalidArgument(_))));
    assert!(matches!(
        gw.bash("echo hi", BashOptions { timeout_ms: Some(0), ..BashOptions::default() }),
        Err(ToolsError::InvalidArgument(_))
    ));
    assert!(matches!(
        gw.bash("echo hi", BashOptions { cwd: Some("../escape".to_owned()), ..BashOptions::default() }),
        Err(ToolsError::PathEscape { .. })
    ));
    assert!(matches!(
        gw.daemon_start("", "echo hi", DaemonStartOptions::default()),
        Err(ToolsError::InvalidArgument(_))
    ));
    assert!(matches!(
        gw.daemon_start("svc", "   ", DaemonStartOptions::default()),
        Err(ToolsError::InvalidArgument(_))
    ));

    // 2. Output that is not UTF-8 (0xFF 0xFE 0x80 0x81 on stdout, 0xC0 0xAF on stderr):
    // no error; the raw bytes are kept and lossy is true.
    let raw_ps = r#"
$out = [byte[]](0xFF, 0xFE, 0x80, 0x81, 0x6F, 0x6B, 0x0A)
[Console]::OpenStandardOutput().Write($out, 0, $out.Length)
$err = [byte[]](0xC0, 0xAF, 0x65, 0x72, 0x72, 0x0A)
[Console]::OpenStandardError().Write($err, 0, $err.Length)
exit 0
"#;
    let (raw_cmd, shell) = if cfg!(windows) {
        (raw_ps, BashShell::PowerShell)
    } else {
        (r"printf '\377\376\200\201ok\n'; printf '\300\257err\n' >&2", BashShell::Auto)
    };
    let non_utf8_res = gw
        .bash(raw_cmd, BashOptions { shell, ..BashOptions::default() })
        .expect("non-UTF-8 command output must succeed without panicking");
    assert_eq!(non_utf8_res.status, ExecStatus::Succeeded);
    // On a 936 locale 0xFF is never valid, so decoding is lossy. Single-byte OEM pages
    // (e.g. 437 on CI) decode every byte losslessly; lossy must then match U+FFFD presence.
    assert_eq!(non_utf8_res.stdout_lossy, non_utf8_res.stdout.contains('\u{FFFD}'));
    if cfg!(not(windows)) {
        assert!(non_utf8_res.stdout_lossy);
    }
    // 0xC0 0xAF is valid OEM Chinese on this Windows locale; lossless transcoding is not corruption.
    assert_eq!(non_utf8_res.stderr_lossy, non_utf8_res.stderr.contains('\u{FFFD}'));
    assert!(non_utf8_res.stderr.ends_with("err\n"));
    // Lossy decoding shows U+FFFD; a single-byte OEM page decodes 0xFF.. as real characters.
    assert_eq!(non_utf8_res.stdout.contains('\u{FFFD}'), non_utf8_res.stdout_lossy);
    assert!(non_utf8_res.stdout.contains("ok"));
    assert!(non_utf8_res.stderr.contains("err"));

    // 3. The output of a command that exits with 0 is folded only if enable_bash_compress is set.
    let noisy_cmd = if cfg!(windows) {
        "for /L %i in (1,1,30) do @echo log-entry-%i"
    } else {
        "for i in {1..30}; do echo log-entry-$i; done"
    };
    let folded = gw.bash(noisy_cmd, BashOptions::default()).expect("compressed exit 0");
    assert_eq!(folded.status, ExecStatus::Succeeded);
    assert!(folded.compressed, "enable_bash_compress=true should fold 30-line exit 0 output");
    assert!(folded.output.contains("bash exit 0 compressed"));
    assert!(folded.output.contains("log-entry-30"));
    assert!(!folded.output.contains("log-entry-1\n"));

    gw.set_features(HarnessFeatures::vanilla_classic()); // enable_bash_compress = false
    let uncompressed = gw.bash(noisy_cmd, BashOptions::default()).expect("uncompressed exit 0");
    assert!(!uncompressed.compressed);
    assert!(uncompressed.output.contains("log-entry-1"));
    assert!(uncompressed.output.contains("log-entry-30"));

    // 4. A failure shows the 10 lines before and after the error, with the whole stack, also if enable_bash_compress is set.
    gw.set_features(HarnessFeatures::ultra_saver());
    let err_ps = r#"
for ($i = 1; $i -le 30; $i++) { Write-Output "prefix-$i" }
Write-Output "TypeError: boom at runtime"
Write-Output "    at stepOne (app.js:10:5)"
Write-Output "    at main (app.js:22:3)"
for ($i = 1; $i -le 30; $i++) { Write-Output "suffix-$i" }
exit 1
"#;
    let err_cmd = if cfg!(windows) {
        err_ps
    } else {
        r#"
for i in {1..30}; do echo "prefix-$i"; done
printf '%s\n' 'TypeError: boom at runtime' '    at stepOne (app.js:10:5)' '    at main (app.js:22:3)'
for i in {1..30}; do echo "suffix-$i"; done
exit 1
"#
    };
    let failed = gw
        .bash(err_cmd, BashOptions { shell, ..BashOptions::default() })
        .expect("failing bash returns Ok with Failed status");
    assert_eq!(failed.status, ExecStatus::Failed);
    assert_eq!(failed.exit_code, Some(1));
    assert!(!failed.compressed);
    let ctx = failed.error_context.expect("error_context must be present");
    assert!(
        !ctx.snippets.is_empty(),
        "exit={:?} duration_ms={} stdout={:?} stderr={:?} output={:?}",
        failed.exit_code,
        failed.duration_ms,
        failed.stdout,
        failed.stderr,
        failed.output
    );
    assert!(failed.output.contains("prefix-21")); // 10 lines before error line
    assert!(failed.output.contains("prefix-30"));
    assert!(failed.output.contains("TypeError: boom at runtime"));
    assert!(failed.output.contains("at stepOne (app.js:10:5)"));
    assert!(failed.output.contains("at main (app.js:22:3)"));
    assert!(failed.output.contains("suffix-1"));
    assert!(failed.output.contains("suffix-10")); // 10 lines after stack end
    assert!(!failed.output.contains("prefix-1\n"));
    assert!(!failed.output.contains("suffix-30"));

    // 5. A held write lock gives WORKSPACE_LOCKED; call_tool works over JSON and writes daemon.changed and job.changed.
    {
        let write_lock = gw.write_lock();
        let _lease = write_lock.try_lock().expect("acquire write lease");
        let locked = gw.bash("echo blocked", BashOptions::default());
        assert_eq!(locked.unwrap_err().rejection_code(), Some(RejectionCode::WorkspaceLocked));
    }

    let (_, sess_id) = gw.bootstrap_session().expect("bootstrap session");
    let json_res = gw.call_tool("h.bash", json!({ "cmd": "echo via_gateway" })).expect("call_tool h.bash");
    assert_eq!(json_res["status"], "succeeded");
    assert!(json_res["stdout"].as_str().unwrap().contains("via_gateway"));

    let d_start = gw
        .call_tool(
            "h.daemon_start",
            json!({ "id": "json-svc", "cmd": "echo json_daemon && ping -n 10 127.0.0.1 >nul" }),
        )
        .expect("call_tool h.daemon_start");
    assert_eq!(d_start["state"], "running");
    let d_stop = gw.call_tool("h.daemon_stop", json!({ "id": "json-svc" })).expect("call_tool h.daemon_stop");
    assert_eq!(d_stop["state"], "stopped");

    let store = fx.open_store();
    let events = store.list_events(sess_id.as_str(), 0, 100).expect("list events");
    assert!(events.iter().any(|e| e.event_type == "job.changed"));
    assert!(events.iter().any(|e| e.event_type == "daemon.changed"));
}

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !is_process_alive(pid)
}

#[derive(Debug)]
struct FailingJobAssigner;

impl JobAssigner for FailingJobAssigner {
    fn assign_process(&self, _job: &JobObject, _process_handle: usize, _pid: u32) -> std::io::Result<()> {
        Err(std::io::Error::new(ErrorKind::PermissionDenied, "nested job forbidden by test policy"))
    }
}

#[derive(Debug)]
struct FailingThreadResumer;

impl ThreadResumer for FailingThreadResumer {
    fn resume_threads(&self, _process_handle: usize) -> std::io::Result<()> {
        Err(std::io::Error::new(ErrorKind::PermissionDenied, "injected ResumeThread u32::MAX failure"))
    }
}

#[test]
#[cfg(windows)]
fn r1_item1_bounded_cleanup_and_lock_free_daemon_teardown() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. With cleanup_timeout = 0 a timeout reports cleanup_incomplete=true at once, and a reaper in the background
    // ends the tree.
    let gc_pid_file = fx.workspace_root.join("reap_gc.pid");
    let cmd = windows_job_fixture::ps_command(&gc_pid_file);
    let clock = Arc::new(ManualClock::new(4_000));
    let hooks = ProcessControlHooks { clock: clock.clone(), ..ProcessControlHooks::default() };
    let (res, gc_pid) = std::thread::scope(|s| {
        let h = s.spawn(|| {
            gw.bash(
                &cmd,
                BashOptions {
                    shell: BashShell::PowerShell,
                    timeout_ms: Some(3200),
                    cleanup_timeout: Some(Duration::ZERO),
                    hooks,
                    ..BashOptions::default()
                },
            )
        });
        let gc_pid = expire_after_ready(&gc_pid_file, &clock, 3200, &mut guard);
        let res = h.join().expect("reap bash thread").expect("timed-out bash returns Ok");
        (res, gc_pid)
    });
    assert_eq!(res.status, ExecStatus::TimedOut);
    assert!(res.cleanup_incomplete);
    assert!(
        res.warnings.iter().any(|w| w.contains("cleanup incomplete")),
        "expected cleanup incomplete warning, got {:?}",
        res.warnings
    );
    assert!(res.output.contains("cleanup incomplete"));
    assert!(
        wait_until_dead(gc_pid, Duration::from_secs(4)),
        "background reaper must still kill grandchild PID {gc_pid}"
    );

    // 2. A daemon that is being stopped must not hold the lock of the map: other daemons can be asked (logs, list).
    let mgr = Arc::new(DaemonManager::new(&fx.workspace_root, Some(fx.open_store())));
    mgr.start("fast-svc", "echo ready && ping -n 30 127.0.0.1 >nul", DaemonStartOptions::default())
        .expect("start fast-svc");

    let slow_gc_file = fx.workspace_root.join("slow_stop_gc.pid");
    let slow_cmd = windows_job_fixture::ps_command(&slow_gc_file);
    mgr.start(
        "slow-svc",
        &slow_cmd,
        DaemonStartOptions {
            shell: BashShell::PowerShell,
            cleanup_timeout: Some(Duration::ZERO),
            ..DaemonStartOptions::default()
        },
    )
    .expect("start slow-svc");
    let slow_gc_pid = wait_for_pid_file(&slow_gc_file);
    guard.track(slow_gc_pid);

    let mgr_stop = Arc::clone(&mgr);
    let stop_join = std::thread::spawn(move || mgr_stop.stop("slow-svc"));
    let q0 = Instant::now();
    let fast_logs = mgr
        .logs("fast-svc", DaemonLogsOptions::default())
        .expect("query fast-svc logs concurrently during slow-svc teardown");
    let listed = mgr.list();
    assert!(
        q0.elapsed() < Duration::from_secs(2),
        "concurrent logs/list must not block on stop teardown: {:?}",
        q0.elapsed()
    );
    assert_eq!(fast_logs.daemon_id.as_str(), "fast-svc");
    assert!(!listed.is_empty());

    let stop_status = stop_join.join().expect("join stop").expect("stop slow-svc");
    assert_eq!(stop_status.state, DaemonState::Stopped);
    assert!(wait_until_dead(slow_gc_pid, Duration::from_secs(4)), "slow-svc grandchild {slow_gc_pid} must be reaped");
    mgr.stop_all();
}

#[test]
#[cfg(windows)]
fn r1_item2_preflight_single_slow_last_file_blocking_read_and_default_traits() {
    let fx = TestFixture::new();
    let single_rs = fx.workspace_root.join("single.rs");
    fs::write(&single_rs, "pub fn one() {}\n").expect("write single.rs");
    let touched = vec![TouchedFile {
        path_display: "single.rs".to_owned(),
        abs_path: single_rs.clone(),
        operation: harness_tools::ChangeOperation::Create,
    }];

    // 1. One slow check: with a 60 ms budget it neither waits for the 3 s check nor reports Passed.
    struct SlowSingleRunner;
    impl SyntaxToolRunner for SlowSingleRunner {
        fn check_syntax(&self, _workspace_root: &Path, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
            std::thread::sleep(Duration::from_secs(3));
            SyntaxToolOutcome::Passed
        }
    }
    let checker_single = SyntaxPreflightChecker::with_timeouts(Arc::new(SlowSingleRunner), Duration::from_millis(60));
    let t0 = Instant::now();
    let r1 = checker_single.check_tier1_with_timeout(&fx.workspace_root, &touched, Duration::from_millis(60));
    assert!(
        t0.elapsed() < Duration::from_millis(1500),
        "single slow check must return promptly at budget, took {:?}",
        t0.elapsed()
    );
    assert_eq!(r1, TierCheckResult::TimedOut);

    // 2. A last file that returns just after the limit is not Passed either.
    struct OverrunRunner;
    impl SyntaxToolRunner for OverrunRunner {
        fn check_syntax(&self, _workspace_root: &Path, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
            std::thread::sleep(Duration::from_millis(45));
            SyntaxToolOutcome::Passed
        }
    }
    let checker_overrun = SyntaxPreflightChecker::with_timeouts(Arc::new(OverrunRunner), Duration::from_millis(20));
    let r_last = checker_overrun.check_tier1_with_timeout(&fx.workspace_root, &touched, Duration::from_millis(20));
    assert_eq!(r_last, TierCheckResult::TimedOut);

    // 3. The default methods check_syntax_with_timeout and check_tier1_with_timeout must respect the limit.
    let r_def_syntax =
        OverrunRunner.check_syntax_with_timeout(&fx.workspace_root, "rs", &single_rs, Duration::from_millis(15));
    assert_eq!(r_def_syntax, SyntaxToolOutcome::Skipped);
    assert_eq!(
        OverrunRunner.check_syntax_with_timeout(&fx.workspace_root, "rs", &single_rs, Duration::ZERO),
        SyntaxToolOutcome::Skipped
    );

    struct NaiveTier1Checker;
    impl PreflightChecker for NaiveTier1Checker {
        fn check_tier1(&self, _workspace_root: &Path, _touched_files: &[TouchedFile]) -> TierCheckResult {
            std::thread::sleep(Duration::from_millis(45));
            TierCheckResult::Passed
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
    assert_eq!(
        NaiveTier1Checker.check_tier1_with_timeout(&fx.workspace_root, &touched, Duration::from_millis(15)),
        TierCheckResult::TimedOut
    );

    // 4. A checker that blocks for ever: the timeout returns at once; the test releases it at its end.
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    struct BlockingRunner(Arc<(Mutex<bool>, Condvar)>);
    impl SyntaxToolRunner for BlockingRunner {
        fn check_syntax(&self, _workspace_root: &Path, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
            let (lock, cvar) = &*self.0;
            let mut done = lock.lock().unwrap();
            while !*done {
                let (g, _) = cvar.wait_timeout(done, Duration::from_secs(2)).unwrap();
                done = g;
            }
            SyntaxToolOutcome::Passed
        }
    }
    let checker_block = Arc::new(SyntaxPreflightChecker::with_timeouts(
        Arc::new(BlockingRunner(Arc::clone(&gate))),
        Duration::from_millis(60),
    ));
    let tb = Instant::now();
    let rb = checker_block.check_tier1_with_timeout(&fx.workspace_root, &touched, Duration::from_millis(60));
    assert_eq!(rb, TierCheckResult::TimedOut);
    assert!(
        tb.elapsed() < Duration::from_millis(1500),
        "blocking read/check inside Tier 1 must abort promptly: {:?}",
        tb.elapsed()
    );

    // The same for a PreflightChecker of the caller through commit_batch.
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures { enable_silent_preflight: true, ..Default::default() },
        Arc::new(NaiveTier1Checker),
    );
    gw.begin_batch(BatchOptions { tier1_timeout: Duration::from_millis(15), ..BatchOptions::default() })
        .expect("begin batch");
    gw.write("src/x.rs", "pub fn x() {}\n", Default::default()).expect("write");
    let report = gw.commit_batch().expect("commit");
    assert_eq!(report.preflight.unwrap().status, PreflightStatus::Skipped);

    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

#[test]
#[cfg(windows)]
fn r1_item3_daemon_concurrent_start_atomic_and_rollback() {
    let fx = TestFixture::new();
    let mgr = Arc::new(DaemonManager::new(&fx.workspace_root, Some(fx.open_store())));
    let counter_file = fx.workspace_root.join("concurrent_start.log");
    let cmd = format!("Add-Content -Path '{}' -Value 'boot'; Start-Sleep -Seconds 30", counter_file.display());

    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let m = Arc::clone(&mgr);
        let b = Arc::clone(&barrier);
        let c = cmd.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            m.start(
                "race-svc",
                &c,
                DaemonStartOptions { shell: BashShell::PowerShell, ..DaemonStartOptions::default() },
            )
        }));
    }

    let mut ok_count = 0usize;
    let mut already_count = 0usize;
    for h in handles {
        match h.join().expect("join racer") {
            Ok(st) => {
                assert_eq!(st.state, DaemonState::Running);
                ok_count += 1;
            }
            Err(ToolsError::DaemonAlreadyRunning { .. }) => {
                already_count += 1;
            }
            Err(other) => panic!("unexpected concurrent start error: {other:?}"),
        }
    }
    assert_eq!(ok_count, 1, "exactly one concurrent start may win");
    assert_eq!(already_count, threads - 1);

    // Wait until the winner has written its file, and check that it ran once.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(txt) = fs::read_to_string(&counter_file) {
            if !txt.trim().is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(150));
    let written = fs::read_to_string(&counter_file).expect("counter file must be written once");
    assert_eq!(
        written.lines().count(),
        1,
        "concurrent same-ID start must execute command strictly once, got: {written:?}"
    );
    let stopped = mgr.stop("race-svc").expect("stop winner");
    assert_eq!(stopped.state, DaemonState::Stopped);

    // A failed start (ResumeThread fails) must free the name, so that the same id can be started at once.
    let fail_res = mgr.start(
        "rollback-svc",
        "echo should_never_run",
        DaemonStartOptions {
            hooks: ProcessControlHooks {
                thread_resumer: Arc::new(FailingThreadResumer),
                ..ProcessControlHooks::default()
            },
            ..DaemonStartOptions::default()
        },
    );
    assert!(fail_res.is_err());
    assert!(matches!(mgr.status("rollback-svc"), Err(ToolsError::DaemonNotFound { .. })));

    let retry = mgr
        .start("rollback-svc", "echo recovered && ping -n 10 127.0.0.1 >nul", DaemonStartOptions::default())
        .expect("retry after failed start must succeed");
    assert_eq!(retry.state, DaemonState::Running);
    mgr.stop_all();
}

#[test]
#[cfg(windows)]
fn r1_item4_resume_thread_failure_kills_and_reaps_child() {
    let fx = TestFixture::new();
    let marker = fx.workspace_root.join("never_created.txt");
    let ps_cmd = format!("Set-Content -Path '{}' -Value 'ran'", marker.display());

    // 1. spawn_tree_with_hooks returns an error if ResumeThread fails, and ends the suspended child.
    let mut raw_cmd = harness_process::command("powershell.exe");
    raw_cmd
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let hooks =
        ProcessControlHooks { thread_resumer: Arc::new(FailingThreadResumer), ..ProcessControlHooks::default() };
    let res = spawn_tree_with_hooks(&mut raw_cmd, &hooks);
    assert!(res.is_err(), "ResumeThread failure must abort startup");
    let err_msg = res.err().unwrap().to_string();
    assert!(err_msg.contains("injected ResumeThread"), "got: {err_msg}");
    assert!(!marker.exists(), "suspended process killed on ResumeThread failure must never execute user code");

    // 2. The same failure through h.bash.
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let bash_err = gw
        .bash(&ps_cmd, BashOptions { shell: BashShell::PowerShell, hooks, ..BashOptions::default() })
        .expect_err("bash with ResumeThread failure must error");
    assert!(bash_err.to_string().contains("injected ResumeThread"));
    assert!(!marker.exists());
}

#[test]
#[cfg(windows)]
fn r1_item5_daemon_exit_watcher_updates_status_cleans_tree_and_emits_event() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (_, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    let gc_file = fx.workspace_root.join("watch_gc.pid");
    let fail_cmd = windows_job_fixture::ps_exit_after_pid_command(&gc_file, 7);
    let st = gw
        .daemon_start(
            "watch-fail",
            &fail_cmd,
            DaemonStartOptions { shell: BashShell::PowerShell, ..DaemonStartOptions::default() },
        )
        .expect("start watch-fail");
    let gc_pid = wait_for_pid_file(&gc_file);
    guard.track(gc_pid);

    // No daemon_logs, daemon_list or daemon_status before: the watcher must publish the end by itself.
    let store = fx.open_store();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut terminal_found = false;
    while Instant::now() < deadline {
        let events = store.list_events(sess_id.as_str(), 0, 100).expect("list events");
        if events.iter().any(|e| {
            e.event_type == "daemon.changed"
                && e.payload_json.get("daemon_id").and_then(|v| v.as_str()) == Some("watch-fail")
                && e.payload_json.get("state").and_then(|v| v.as_str()) == Some("failed")
                && e.payload_json.get("pid").is_none()
        }) {
            terminal_found = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        terminal_found,
        "exit watcher must proactively emit terminal daemon.changed event without polling DaemonManager"
    );

    let after = gw.daemons().status("watch-fail").expect("read status");
    assert_eq!(after.state, DaemonState::Failed);
    assert_eq!(after.exit_code, Some(7));
    assert_eq!(after.pid, None);
    assert!(after.stopped_at_ms.is_some());
    assert!(wait_until_dead(gc_pid, Duration::from_secs(2)), "exit watcher must clean residual grandchild {gc_pid}");

    // A normal end with exit 0 becomes Stopped the same way.
    gw.daemon_start(
        "watch-ok",
        "exit 0",
        DaemonStartOptions { shell: BashShell::PowerShell, ..DaemonStartOptions::default() },
    )
    .expect("start watch-ok");
    let ok_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < ok_deadline {
        if let Ok(s) = gw.daemons().status("watch-ok") {
            if s.state == DaemonState::Stopped {
                assert_eq!(s.exit_code, Some(0));
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("watch-ok did not transition to Stopped automatically (original started pid {:?})", st.pid);
}

#[test]
#[cfg(windows)]
fn r1_item6_daemon_log_chunk_preserves_utf8_across_64kib_boundary() {
    // 1. The split alone: 65535 'a' and a character of 3 bytes must not be cut at 65536.
    let mut buf = vec![b'a'; 65_535];
    buf.extend_from_slice("中TAIL".as_bytes());
    let split1 = utf8_safe_split_index(&buf, 65_536);
    assert_eq!(split1, 65_535);
    let tail_slice = &buf[split1..];
    assert_eq!(std::str::from_utf8(tail_slice).unwrap(), "中TAIL");

    // 4-byte emoji '🚀' straddling boundary
    let mut buf4 = vec![b'x'; 65_534];
    buf4.extend_from_slice("🚀ok".as_bytes());
    assert_eq!(utf8_safe_split_index(&buf4, 65_536), 65_534);

    // A byte that is no UTF-8 (0xFF) must move the position on, never stop the loop.
    let mut bad = vec![b'b'; 65_535];
    bad.push(0xFF);
    bad.push(b'z');
    assert_eq!(utf8_safe_split_index(&bad, 65_536), 65_536);

    // 2. The log of a daemon across the border of 64 KiB is complete, with lossy=false.
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let ps_cmd = "$s = [Console]::OpenStandardOutput(); $a = [System.Text.Encoding]::ASCII.GetBytes(('a' * 65535)); $u = [System.Text.Encoding]::UTF8.GetBytes(\"中TAIL\" + [char]10); $s.Write($a, 0, $a.Length); $s.Write($u, 0, $u.Length); $s.Flush()";
    gw.daemon_start(
        "utf8-64k",
        ps_cmd,
        DaemonStartOptions { shell: BashShell::PowerShell, ..DaemonStartOptions::default() },
    )
    .expect("start utf8-64k");

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(st) = gw.daemons().status("utf8-64k") {
            if st.state == DaemonState::Stopped {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let logs = gw.daemon_logs("utf8-64k", DaemonLogsOptions { lines: Some(10) }).expect("fetch logs");
    assert!(logs.lines.len() >= 2, "expected 64KiB split into >=2 lines, got {}", logs.lines.len());
    assert!(
        logs.lines.iter().all(|l| !l.lossy),
        "cross-64KiB UTF-8 char must not be marked lossy: {:?}",
        logs.lines.iter().map(|l| (l.text.len(), l.lossy)).collect::<Vec<_>>()
    );
    let joined: String = logs.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(joined, format!("{}中TAIL", "a".repeat(65_535)));
}

#[test]
#[cfg(windows)]
fn r1_item7_bash_truncated_flags_and_store_metadata() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    let out_200 = "O".repeat(200);
    let err_200 = "E".repeat(200);
    let res = gw
        .bash(
            &format!("echo {out_200} & echo {err_200} 1>&2"),
            BashOptions { shell: BashShell::Cmd, max_capture_bytes: Some(32), ..BashOptions::default() },
        )
        .expect("truncated bash returns Ok");
    assert_eq!(res.status, ExecStatus::Succeeded);
    assert!(res.stdout_truncated);
    assert!(res.stderr_truncated);
    assert!(res.stdout.len() <= 32);
    assert!(res.stderr.len() <= 32);
    assert!(
        res.output.contains("truncated")
            && res.output.contains("stdout_truncated=true")
            && res.output.contains("stderr_truncated=true"),
        "rendered output must explicitly warn about truncation, got: {}",
        res.output
    );

    let meta_ref = res.output_meta_ref.expect("output_meta_ref must be stored");
    let store = fx.open_store();
    let meta_bytes =
        store.get_blob(&meta_ref.blake3).expect("read output metadata blob").expect("metadata blob must exist");
    let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).expect("parse metadata json");
    assert_eq!(meta["stdout_truncated"], json!(true));
    assert_eq!(meta["stderr_truncated"], json!(true));
    assert_eq!(meta["max_capture_bytes"], json!(32));

    // The other way round: below the limit, truncated stays false and there is no note.
    let clean = gw
        .bash(
            "echo short",
            BashOptions { shell: BashShell::Cmd, max_capture_bytes: Some(4096), ..BashOptions::default() },
        )
        .expect("clean bash");
    assert!(!clean.stdout_truncated);
    assert!(!clean.stderr_truncated);
    assert!(!clean.output.contains("truncated"));
    assert!(clean.output_ref.is_some() && clean.output_meta_ref.is_none(), "a clean run needs no metadata");
}

#[test]
#[cfg(windows)]
fn r1_item8_job_assign_failure_degrades_to_toolhelp_with_warning() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. h.bash whose assignment to the job object fails: it runs with a warning, and a timeout still ends the grandchild
    // by its parent links.
    let gc_pid_file = fx.workspace_root.join("toolhelp_bash_gc.pid");
    let bash_cmd = windows_job_fixture::ps_command(&gc_pid_file);
    let th_clock = Arc::new(ManualClock::new(40_000));
    let hooks = ProcessControlHooks {
        job_assigner: Arc::new(FailingJobAssigner),
        clock: th_clock.clone(),
        ..ProcessControlHooks::default()
    };
    let (res, gc_pid) = std::thread::scope(|s| {
        let h_hooks = hooks.clone();
        let h = s.spawn(|| {
            gw.bash(
                &bash_cmd,
                BashOptions {
                    shell: BashShell::PowerShell,
                    timeout_ms: Some(4500),
                    hooks: h_hooks,
                    ..BashOptions::default()
                },
            )
        });
        let gc_pid = expire_after_ready(&gc_pid_file, &th_clock, 4500, &mut guard);
        let res = h.join().expect("degraded bash thread").expect("degraded bash executes and times out cleanly");
        (res, gc_pid)
    });
    assert_eq!(res.status, ExecStatus::TimedOut);
    assert!(
        res.warnings.iter().any(|w| w.contains("ToolHelp") && w.contains("nested job forbidden")),
        "expected ToolHelp fallback warning, got {:?}",
        res.warnings
    );
    assert!(res.output.contains("ToolHelp"), "rendered output must not stay silent on fallback: {}", res.output);
    assert!(
        wait_until_dead(gc_pid, Duration::from_secs(2)),
        "grandchild PID {gc_pid} must be terminated via ToolHelp fallback"
    );

    // 2. daemon_start with the same failure: it runs with a warning, and stop ends the grandchild.
    let d_gc_file = fx.workspace_root.join("toolhelp_daemon_gc.pid");
    let d_cmd = windows_job_fixture::ps_command(&d_gc_file);
    let d_status = gw
        .daemon_start(
            "degraded-svc",
            &d_cmd,
            DaemonStartOptions { shell: BashShell::PowerShell, hooks, ..DaemonStartOptions::default() },
        )
        .expect("degraded daemon_start succeeds");
    assert_eq!(d_status.state, DaemonState::Running);
    assert!(
        d_status.warnings.iter().any(|w| w.contains("ToolHelp") && w.contains("nested job forbidden")),
        "daemon status must include fallback warning: {:?}",
        d_status.warnings
    );

    let d_gc_pid = wait_for_pid_file(&d_gc_file);
    guard.track(d_gc_pid);

    let stopped = gw.daemon_stop("degraded-svc").expect("stop degraded daemon");
    assert_eq!(stopped.state, DaemonState::Stopped);
    assert!(
        wait_until_dead(d_gc_pid, Duration::from_secs(2)),
        "daemon grandchild PID {d_gc_pid} must be terminated via ToolHelp fallback"
    );
}

#[test]
#[cfg(windows)]
fn r2_a_preflight_timeout_preserves_prior_failure_diagnostics() {
    let fx = TestFixture::new();
    let bad_json = fx.workspace_root.join("bad.json");
    let slow_rs = fx.workspace_root.join("slow.rs");
    fs::write(&bad_json, "{ invalid json").expect("write bad json");
    fs::write(&slow_rs, "pub fn slow() {}\n").expect("write slow rs");

    struct SlowAfterJsonRunner(Arc<ManualClock>);
    impl SyntaxToolRunner for SlowAfterJsonRunner {
        fn check_syntax(&self, _workspace_root: &Path, _ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
            self.0.advance_ms(250);
            SyntaxToolOutcome::Passed
        }
    }

    let clock = Arc::new(ManualClock::new(0));
    let checker = Arc::new(
        SyntaxPreflightChecker::with_timeouts(Arc::new(SlowAfterJsonRunner(clock.clone())), Duration::from_millis(80))
            .with_manual_clock(clock.clone()),
    );

    // 1. Direct Tier 1 check: bad.json fails before slow.rs exhausts budget -> must return Failed, not TimedOut.
    let touched = vec![
        TouchedFile {
            path_display: "bad.json".to_owned(),
            abs_path: bad_json,
            operation: harness_tools::ChangeOperation::Create,
        },
        TouchedFile {
            path_display: "slow.rs".to_owned(),
            abs_path: slow_rs,
            operation: harness_tools::ChangeOperation::Create,
        },
    ];
    let res = checker.check_tier1_with_timeout(&fx.workspace_root, &touched, Duration::from_millis(80));
    assert_eq!(harness_types::Clock::monotonic_ms(clock.as_ref()), 250);
    match res {
        TierCheckResult::Failed { diagnostics } => {
            assert!(
                diagnostics.iter().any(|d| d.path.as_deref() == Some("bad.json")),
                "must preserve bad.json diagnostic, got {diagnostics:?}"
            );
        }
        other => panic!("expected TierCheckResult::Failed with prior JSON diagnostic, got {other:?}"),
    }

    // 2. End-to-end ToolGateway::commit_batch: bad.json + slow.rs -> Failed + squash disallowed.
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures { enable_silent_preflight: true, ..Default::default() },
        checker,
    );
    gw.begin_batch(BatchOptions { tier1_timeout: Duration::from_millis(80), ..BatchOptions::default() })
        .expect("begin batch");
    gw.write("bad2.json", "{ \"broken\": ", Default::default()).expect("write bad2.json");
    gw.write("src/slow.rs", "pub fn s() {}\n", Default::default()).expect("write slow.rs");

    let report = gw.commit_batch().expect("commit batch");
    assert_eq!(harness_types::Clock::monotonic_ms(clock.as_ref()), 500);
    assert!(!report.squash_allowed, "prior failure must block squash even on timeout");
    assert_eq!(report.rejection_code, Some(RejectionCode::PreflightFailedNoSquash));
    let pf = report.preflight.expect("preflight outcome present");
    assert_eq!(pf.status, PreflightStatus::Failed);
    assert!(
        pf.diagnostics.iter().any(|d| d.path.as_deref() == Some("bad2.json")),
        "gateway preflight diagnostics must retain bad2.json failure: {:?}",
        pf.diagnostics
    );
}

#[test]
#[cfg(windows)]
fn r2_b_daemon_fast_exit_never_drops_terminal_state_or_event_order() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (_, sess_id) = gw.bootstrap_session().expect("bootstrap session");
    let store = fx.open_store();

    // Ten daemons that end at once with exit /b 1: the end is never lost, and the events are always running -> failed.
    for i in 0..10 {
        let id = format!("fast-exit-{i}");
        gw.daemon_start(
            &id,
            "exit /b 1",
            DaemonStartOptions { shell: BashShell::Cmd, ..DaemonStartOptions::default() },
        )
        .expect("start fast-exit daemon");

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut matched_events = Vec::new();
        while Instant::now() < deadline {
            let events = store.list_events(sess_id.as_str(), 0, 200).expect("list events");
            matched_events = events
                .into_iter()
                .filter(|e| {
                    e.event_type == "daemon.changed"
                        && e.payload_json.get("daemon_id").and_then(|v| v.as_str()) == Some(id.as_str())
                })
                .collect();
            if matched_events.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(
            matched_events.len(),
            2,
            "iteration {i}: expected [running, failed] events for {id}, got {:?}",
            matched_events.iter().map(|e| (&e.gseq, &e.payload_json)).collect::<Vec<_>>()
        );
        assert_eq!(
            matched_events[0].payload_json.get("state").and_then(|v| v.as_str()),
            Some("running"),
            "iteration {i}: startup running event must come first"
        );
        assert_eq!(
            matched_events[1].payload_json.get("state").and_then(|v| v.as_str()),
            Some("failed"),
            "iteration {i}: terminal failed event must follow running"
        );
        assert!(matched_events[0].gseq < matched_events[1].gseq);

        let st = gw.daemons().status(&id).expect("status present");
        assert_eq!(st.state, DaemonState::Failed, "iteration {i} final state");
        assert_eq!(st.exit_code, Some(1));
        assert_eq!(st.pid, None);
    }

    // The same with exit /b 0 ends as Stopped.
    gw.daemon_start(
        "fast-exit-ok",
        "exit /b 0",
        DaemonStartOptions { shell: BashShell::Cmd, ..DaemonStartOptions::default() },
    )
    .expect("start fast-exit-ok");
    let ok_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(st) = gw.daemons().status("fast-exit-ok") {
            if st.state == DaemonState::Stopped {
                assert_eq!(st.exit_code, Some(0));
                break;
            }
        }
        assert!(Instant::now() < ok_deadline, "fast-exit-ok never reached Stopped");
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
#[cfg(windows)]
fn r2_c_toolhelp_fallback_marks_cleanup_incomplete_and_warns() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let hooks = ProcessControlHooks { job_assigner: Arc::new(FailingJobAssigner), ..ProcessControlHooks::default() };

    // 1. Without a job object even a command that ended normally is reported as incompletely cleaned up.
    let res = gw
        .bash("echo degraded_ok", BashOptions { shell: BashShell::Cmd, hooks: hooks.clone(), ..BashOptions::default() })
        .expect("degraded bash succeeds");
    assert_eq!(res.status, ExecStatus::Succeeded);
    assert!(res.cleanup_incomplete, "ToolHelp fallback must always set cleanup_incomplete=true");
    assert!(
        res.warnings.iter().any(|w| w.contains("detached descendants could not be tracked")),
        "missing incomplete tracking warning in {:?}",
        res.warnings
    );
    assert!(
        res.output.contains("detached descendants could not be tracked"),
        "rendered output must surface incomplete tracking warning: {}",
        res.output
    );
    let meta_ref = res.output_meta_ref.expect("metadata ref recorded");
    let meta_bytes = fx.open_store().get_blob(&meta_ref.blake3).expect("read meta").expect("meta exists");
    let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).expect("parse meta");
    assert_eq!(meta["cleanup_incomplete"], json!(true));

    // 2. So is a daemon that was stopped.
    gw.daemon_start(
        "degraded-flag-svc",
        "ping -n 30 127.0.0.1 >nul",
        DaemonStartOptions { shell: BashShell::Cmd, hooks, ..DaemonStartOptions::default() },
    )
    .expect("start degraded daemon");
    let stopped = gw.daemon_stop("degraded-flag-svc").expect("stop degraded daemon");
    assert_eq!(stopped.state, DaemonState::Stopped);
    assert!(stopped.cleanup_incomplete, "degraded daemon teardown must mark cleanup_incomplete=true");
    assert!(
        stopped.warnings.iter().any(|w| w.contains("detached descendants could not be tracked")),
        "missing incomplete tracking warning in daemon status: {:?}",
        stopped.warnings
    );
}

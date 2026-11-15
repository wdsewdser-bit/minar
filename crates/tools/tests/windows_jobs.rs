//! W10 黄金契约测试：Windows Job Object 进程树管控、预检超时、h.daemon_start/logs/stop、
//! exit 0 按开关折叠、报错前后 10 行（含栈）提取与边界反例。
//! W10 Golden Contract Tests: Windows Job Object process-tree isolation, preflight timeout,
//! h.daemon_start/logs/stop, feature-gated exit-0 folding, +-10-line error/stack extraction, and edge cases.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_store::{Store, StoreConfig};
use harness_tools::{
    is_process_alive, run_command_with_timeout, BatchOptions, BashOptions, BashShell,
    CancelToken, CommandExecOutcome, DaemonLogsOptions, DaemonStartOptions, ExecStatus,
    PreflightChecker, PreflightStatus, SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner,
    TierCheckResult, ToolGateway, ToolsError, TouchedFile,
};
use harness_types::events::DaemonState;
use harness_types::{HarnessFeatures, RejectionCode};
use serde_json::json;
use tempfile::TempDir;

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
        Self {
            _temp: temp,
            workspace_root,
            store_root,
        }
    }

    fn open_store(&self) -> Store {
        Store::open(StoreConfig::new(&self.store_root)).expect("open store")
    }
}

/// 测试兜底 PID 清理守卫：即使测试中途 panic，也确保清理外部进程。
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
                    let _ = Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &pid.to_string()])
                        .output();
                }
            }
        }
    }
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 {
                    return pid;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PID file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[cfg(windows)]
fn grandchild_process_killed_on_bash_timeout_cmd_and_powershell() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. cmd.exe -> powershell.exe (child) -> powershell.exe (grandchild) 三级进程树：
    // 孙进程自己写出 PID 后 sleep 60 秒；h.bash 设 2000ms 超时，必须强杀父子孙整棵树。
    let gc_pid_file = fx.workspace_root.join("cmd_grandchild.pid");
    let inner_ps = format!(
        "$PID | Out-File -Encoding ascii '{}'; Start-Sleep -Seconds 60",
        gc_pid_file.display()
    );
    let cmd_str = format!(
        "powershell -NoProfile -NonInteractive -Command \"Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','{}' -WindowStyle Hidden -Wait\"",
        inner_ps.replace('\'', "''")
    );

    let started = Instant::now();
    let res = gw
        .bash(
            &cmd_str,
            BashOptions {
                timeout_ms: Some(2200),
                shell: BashShell::Cmd,
                ..BashOptions::default()
            },
        )
        .expect("bash timeout should return Ok(BashResult)");
    let elapsed = started.elapsed();

    assert!(res.timed_out, "expected timed_out=true, got {res:?}");
    assert_eq!(res.status, ExecStatus::TimedOut);
    assert_eq!(res.exit_code, None);
    assert!(
        elapsed < Duration::from_secs(10),
        "timed out bash should return promptly, took {elapsed:?}"
    );

    let gc_pid: u32 = fs::read_to_string(&gc_pid_file)
        .expect("grandchild must have started and written PID before timeout")
        .trim()
        .parse()
        .expect("parse grandchild PID");
    guard.track(gc_pid);

    assert!(
        !is_process_alive(gc_pid),
        "grandchild PID {gc_pid} spawned via cmd->powershell must be terminated after Job Object timeout"
    );

    // 2. 直接用 BashShell::PowerShell 起孙进程（powershell -> cmd -> ping/sleep）：同样必须全树消失。
    let ps_gc_pid_file = fx.workspace_root.join("ps_grandchild.pid");
    let ps_script = format!(
        "$c = Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','$PID | Out-File -Encoding ascii ''{}''; Start-Sleep -Seconds 60' -WindowStyle Hidden -PassThru; Start-Sleep -Seconds 60",
        ps_gc_pid_file.display()
    );
    let res2 = gw
        .bash(
            &ps_script,
            BashOptions {
                timeout_ms: Some(2200),
                shell: BashShell::PowerShell,
                ..BashOptions::default()
            },
        )
        .expect("powershell bash timeout");
    assert!(res2.timed_out);

    let gc2_pid: u32 = fs::read_to_string(&ps_gc_pid_file)
        .expect("powershell grandchild must have written PID")
        .trim()
        .parse()
        .expect("parse ps grandchild PID");
    guard.track(gc2_pid);
    assert!(
        !is_process_alive(gc2_pid),
        "powershell grandchild PID {gc2_pid} must be terminated on timeout"
    );
}

#[test]
#[cfg(windows)]
fn preflight_timeout_kills_grandchild_process_tree_and_bounds_tier1() {
    let fx = TestFixture::new();
    let mut guard = PidCleanupGuard::new();

    // 1. W04 遗留项验证：run_command_with_timeout 超时必须通过 Job Object 杀死孙进程。
    let pf_gc_pid_file = fx.workspace_root.join("preflight_gc.pid");
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &format!(
            "Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','$PID | Out-File -Encoding ascii ''{}''; Start-Sleep -Seconds 60' -WindowStyle Hidden -Wait",
            pf_gc_pid_file.display()
        ),
    ]);

    let started = Instant::now();
    let out = run_command_with_timeout(cmd, None, Duration::from_millis(2000));
    assert!(
        matches!(out, CommandExecOutcome::TimedOut),
        "expected TimedOut, got {out:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(8));

    let pf_gc_pid: u32 = fs::read_to_string(&pf_gc_pid_file)
        .expect("preflight grandchild PID written")
        .trim()
        .parse()
        .expect("parse preflight grandchild PID");
    guard.track(pf_gc_pid);
    assert!(
        !is_process_alive(pf_gc_pid),
        "preflight grandchild PID {pf_gc_pid} must be killed by Job Object on timeout"
    );

    // 2. 预检整体 Tier 1 阶段超时预算控制：多文件总耗时超预算时及时截断并标为 Skipped（放行折叠）。
    struct SlowRunner;
    impl SyntaxToolRunner for SlowRunner {
        fn check_syntax(
            &self,
            _workspace_root: &Path,
            _ext_lower: &str,
            _file_path: &Path,
        ) -> SyntaxToolOutcome {
            std::thread::sleep(Duration::from_millis(120));
            SyntaxToolOutcome::Passed
        }
    }

    let checker = Arc::new(SyntaxPreflightChecker::with_timeouts(
        Arc::new(SlowRunner),
        Duration::from_millis(150),
    ));
    let mut files = Vec::new();
    for i in 0..4 {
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
    assert!(
        t0.elapsed() < Duration::from_millis(400),
        "Tier 1 should abort promptly once total timeout budget expires"
    );
    assert_eq!(tier1, TierCheckResult::TimedOut);

    // 通过 ToolGateway::commit_batch + BatchOptions.tier1_timeout 端到端验证。
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures {
            enable_silent_preflight: true,
            ..Default::default()
        },
        checker,
    );
    gw.begin_batch(BatchOptions {
        tier1_timeout: Duration::from_millis(150),
        ..BatchOptions::default()
    })
    .expect("begin batch");
    gw.write("src/a.rs", "pub fn a() {}\n", Default::default())
        .expect("write a");
    gw.write("src/b.rs", "pub fn b() {}\n", Default::default())
        .expect("write b");
    gw.write("src/c.rs", "pub fn c() {}\n", Default::default())
        .expect("write c");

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

    // 1. 预先已取消的令牌：绝不派生进程且立刻返回 Cancelled。
    let pre_cancel = CancelToken::new();
    pre_cancel.cancel();
    let pre_res = gw
        .bash(
            "echo should_not_run",
            BashOptions {
                cancel: Some(pre_cancel),
                ..BashOptions::default()
            },
        )
        .expect("pre-cancelled bash");
    assert_eq!(pre_res.status, ExecStatus::Cancelled);
    assert!(pre_res.cancelled);
    assert!(!pre_res.timed_out);
    assert!(pre_res.stdout.is_empty());

    // 2. 运行中取消与超时并发竞态：多次循环在接近超时窗口同时触发 cancel，均不得挂起或留孤儿。
    for round in 0..3 {
        let gc_file = fx.workspace_root.join(format!("race_gc_{round}.pid"));
        let cmd_str = format!(
            "powershell -NoProfile -NonInteractive -Command \"Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','$PID | Out-File -Encoding ascii ''{}''; Start-Sleep -Seconds 60' -WindowStyle Hidden -Wait\"",
            gc_file.display()
        );
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        let gc_file_bg = gc_file.clone();

        let killer_thread = std::thread::spawn(move || {
            let pid = wait_for_pid_file(&gc_file_bg, Duration::from_secs(5));
            // 故意紧邻超时（或略早）触发取消，制造取消/超时竞态
            if round % 2 == 0 {
                std::thread::sleep(Duration::from_millis(50));
            }
            cancel_bg.cancel();
            pid
        });

        let res = gw
            .bash(
                &cmd_str,
                BashOptions {
                    timeout_ms: Some(2500),
                    cancel: Some(cancel),
                    ..BashOptions::default()
                },
            )
            .expect("bash race");

        let gc_pid = killer_thread.join().expect("join killer thread");
        guard.track(gc_pid);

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

    // 1. 停止/查询不存在的守护进程 -> 返回 DaemonNotFound。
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

    // 2. 启动带孙进程的守护进程 -> 重复启动同名被拒绝且原进程不受影响 -> stop 整树清理。
    let gc_pid_file = fx.workspace_root.join("daemon_gc.pid");
    let daemon_cmd = format!(
        "powershell -NoProfile -NonInteractive -Command \"Write-Output 'boot-ok'; Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','$PID | Out-File -Encoding ascii ''{}''; Start-Sleep -Seconds 60' -WindowStyle Hidden -Wait\"",
        gc_pid_file.display()
    );
    let st = gw
        .daemon_start("web-dev", &daemon_cmd, DaemonStartOptions::default())
        .expect("start daemon");
    assert_eq!(st.state, DaemonState::Running);
    let parent_pid = st.pid.expect("daemon pid");
    guard.track(parent_pid);

    let gc_pid = wait_for_pid_file(&gc_pid_file, Duration::from_secs(6));
    guard.track(gc_pid);
    assert!(is_process_alive(parent_pid));
    assert!(is_process_alive(gc_pid));

    // 重复启动同名守护 -> DaemonAlreadyRunning，原 PID 仍然存活。
    let dup = gw.daemon_start("web-dev", "echo duplicate", DaemonStartOptions::default());
    assert!(
        matches!(dup, Err(ToolsError::DaemonAlreadyRunning { .. })),
        "expected DaemonAlreadyRunning, got {dup:?}"
    );
    assert!(is_process_alive(parent_pid));
    assert!(is_process_alive(gc_pid));

    // 轮询日志至少看到 boot-ok。
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let logs = gw
            .daemon_logs("web-dev", DaemonLogsOptions { lines: Some(10) })
            .expect("daemon logs");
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

    // 停止后可用同名重新启动。
    let restarted = gw
        .daemon_start("web-dev", "echo restarted", DaemonStartOptions::default())
        .expect("restart stopped daemon id");
    assert_eq!(restarted.daemon_id.as_str(), "web-dev");
    let _ = gw.daemon_stop("web-dev");

    // 3. 日志超出环形缓冲上限：上限 10 行，输出 45 行，必须只保留最新 10 行并记录淘汰数。
    let flood_cmd = "for /L %i in (1,1,45) do @echo ring-line-%i";
    gw.daemon_start(
        "flood-svc",
        flood_cmd,
        DaemonStartOptions {
            max_log_lines: Some(10),
            ..DaemonStartOptions::default()
        },
    )
    .expect("start flood daemon");

    let flood_deadline = Instant::now() + Duration::from_secs(5);
    let logs = loop {
        let l = gw
            .daemon_logs("flood-svc", DaemonLogsOptions { lines: Some(50) })
            .expect("flood logs");
        if l.total_lines >= 45 {
            break l;
        }
        assert!(
            Instant::now() < flood_deadline,
            "flood logs only captured {} lines",
            l.total_lines
        );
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

    // 4. 宿主进程（ToolGateway）Drop 时不留孤儿：不显式调 daemon_stop，直接 drop(gw)。
    let drop_gc_file = fx.workspace_root.join("drop_gc.pid");
    let drop_cmd = format!(
        "powershell -NoProfile -NonInteractive -Command \"Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','$PID | Out-File -Encoding ascii ''{}''; Start-Sleep -Seconds 60' -WindowStyle Hidden -Wait\"",
        drop_gc_file.display()
    );
    let drop_st = gw
        .daemon_start("orphan-check", &drop_cmd, DaemonStartOptions::default())
        .expect("start orphan-check daemon");
    let drop_parent_pid = drop_st.pid.expect("drop daemon pid");
    guard.track(drop_parent_pid);
    let drop_gc_pid = wait_for_pid_file(&drop_gc_file, Duration::from_secs(6));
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

#[test]
#[cfg(windows)]
fn non_utf8_output_empty_command_compression_and_error_stack_extraction() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(), // enable_bash_compress = true
    );

    // 1. 空命令与非法参数拒绝。
    assert!(matches!(
        gw.bash("", BashOptions::default()),
        Err(ToolsError::InvalidArgument(_))
    ));
    assert!(matches!(
        gw.bash("   \t  ", BashOptions::default()),
        Err(ToolsError::InvalidArgument(_))
    ));
    assert!(matches!(
        gw.bash(
            "echo hi",
            BashOptions {
                timeout_ms: Some(0),
                ..BashOptions::default()
            }
        ),
        Err(ToolsError::InvalidArgument(_))
    ));
    assert!(matches!(
        gw.bash(
            "echo hi",
            BashOptions {
                cwd: Some("../escape".to_owned()),
                ..BashOptions::default()
            }
        ),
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

    // 2. 非 UTF-8 命令输出（raw bytes 含无效序列 0xFF 0xFE 0x80 0x81 与 stderr 0xC0 0xAF）：
    // 绝不报错崩溃，保留 raw bytes 并标记 lossy=true。
    let raw_ps = r#"
$out = [byte[]](0xFF, 0xFE, 0x80, 0x81, 0x6F, 0x6B, 0x0A)
[Console]::OpenStandardOutput().Write($out, 0, $out.Length)
$err = [byte[]](0xC0, 0xAF, 0x65, 0x72, 0x72, 0x0A)
[Console]::OpenStandardError().Write($err, 0, $err.Length)
exit 0
"#;
    let non_utf8_res = gw
        .bash(
            raw_ps,
            BashOptions {
                shell: BashShell::PowerShell,
                ..BashOptions::default()
            },
        )
        .expect("non-UTF-8 command output must succeed without panicking");
    assert_eq!(non_utf8_res.status, ExecStatus::Succeeded);
    assert!(non_utf8_res.stdout_lossy);
    assert!(non_utf8_res.stderr_lossy);
    assert_eq!(
        non_utf8_res.raw_stdout,
        vec![0xFF, 0xFE, 0x80, 0x81, b'o', b'k', b'\n']
    );
    assert_eq!(
        non_utf8_res.raw_stderr,
        vec![0xC0, 0xAF, b'e', b'r', b'r', b'\n']
    );
    assert!(non_utf8_res.stdout.contains('\u{FFFD}'));
    assert!(non_utf8_res.stdout.contains("ok"));
    assert!(non_utf8_res.stderr.contains("err"));

    // 3. exit 0 输出按 enable_bash_compress 特性开关自动折叠/关闭。
    let noisy_cmd = "for /L %i in (1,1,30) do @echo log-entry-%i";
    let folded = gw
        .bash(noisy_cmd, BashOptions::default())
        .expect("compressed exit 0");
    assert_eq!(folded.status, ExecStatus::Succeeded);
    assert!(folded.compressed, "enable_bash_compress=true should fold 30-line exit 0 output");
    assert!(folded.output.contains("bash exit 0 compressed"));
    assert!(folded.output.contains("log-entry-30"));
    assert!(!folded.output.contains("log-entry-1\n"));

    gw.set_features(HarnessFeatures::vanilla_classic()); // enable_bash_compress = false
    let uncompressed = gw
        .bash(noisy_cmd, BashOptions::default())
        .expect("uncompressed exit 0");
    assert!(!uncompressed.compressed);
    assert!(uncompressed.output.contains("log-entry-1"));
    assert!(uncompressed.output.contains("log-entry-30"));

    // 4. 报错时提取错误附近前后 10 行（含完整调用栈），即使 enable_bash_compress = true 也不折叠。
    gw.set_features(HarnessFeatures::ultra_saver());
    let err_ps = r#"
for ($i = 1; $i -le 30; $i++) { Write-Output "prefix-$i" }
Write-Output "TypeError: boom at runtime"
Write-Output "    at stepOne (app.js:10:5)"
Write-Output "    at main (app.js:22:3)"
for ($i = 1; $i -le 30; $i++) { Write-Output "suffix-$i" }
exit 1
"#;
    let failed = gw
        .bash(
            err_ps,
            BashOptions {
                shell: BashShell::PowerShell,
                ..BashOptions::default()
            },
        )
        .expect("failing bash returns Ok with Failed status");
    assert_eq!(failed.status, ExecStatus::Failed);
    assert_eq!(failed.exit_code, Some(1));
    assert!(!failed.compressed);
    let ctx = failed.error_context.expect("error_context must be present");
    assert!(!ctx.snippets.is_empty());
    assert!(failed.output.contains("prefix-21")); // 10 lines before error line
    assert!(failed.output.contains("prefix-30"));
    assert!(failed.output.contains("TypeError: boom at runtime"));
    assert!(failed.output.contains("at stepOne (app.js:10:5)"));
    assert!(failed.output.contains("at main (app.js:22:3)"));
    assert!(failed.output.contains("suffix-1"));
    assert!(failed.output.contains("suffix-10")); // 10 lines after stack end
    assert!(!failed.output.contains("prefix-1\n"));
    assert!(!failed.output.contains("suffix-30"));

    // 5. 工作区写锁冲突 WORKSPACE_LOCKED 与 call_tool JSON 分发（含 daemon.changed / job.changed 事件落盘）。
    {
        let write_lock = gw.write_lock();
        let _lease = write_lock.try_lock().expect("acquire write lease");
        let locked = gw.bash("echo blocked", BashOptions::default());
        assert_eq!(
            locked.unwrap_err().rejection_code(),
            Some(RejectionCode::WorkspaceLocked)
        );
    }

    let (_, sess_id) = gw.bootstrap_session().expect("bootstrap session");
    let json_res = gw
        .call_tool("h.bash", json!({ "cmd": "echo via_gateway" }))
        .expect("call_tool h.bash");
    assert_eq!(json_res["status"], "succeeded");
    assert!(json_res["stdout"].as_str().unwrap().contains("via_gateway"));

    let d_start = gw
        .call_tool(
            "h.daemon_start",
            json!({ "id": "json-svc", "cmd": "echo json_daemon && ping -n 10 127.0.0.1 >nul" }),
        )
        .expect("call_tool h.daemon_start");
    assert_eq!(d_start["state"], "running");
    let d_stop = gw
        .call_tool("h.daemon_stop", json!({ "id": "json-svc" }))
        .expect("call_tool h.daemon_stop");
    assert_eq!(d_stop["state"], "stopped");

    let store = fx.open_store();
    let events = store
        .list_events(sess_id.as_str(), 0, 100)
        .expect("list events");
    assert!(events.iter().any(|e| e.event_type == "job.changed"));
    assert!(events.iter().any(|e| e.event_type == "daemon.changed"));
}

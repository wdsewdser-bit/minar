//! W12 黄金契约测试：常驻预热 Node Runner、vm.createContext 隔离、迟到 Timer 吊销、
//! ToolGateway IPC、权限拒绝、崩溃重启与取消杀进程树。

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_tools::{
    is_process_alive, BatchOptions, CancelToken, RunCodeConfig, RunCodeHost, RunCodeRunner,
    ToolGateway, ToolsError,
};
use harness_types::HarnessFeatures;
use serde_json::Value;
use tempfile::TempDir;

fn new_gateway_harness() -> (TempDir, std::path::PathBuf, ToolGateway) {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let ws_path = dir.path().join("workspace");
    fs::create_dir_all(&ws_path).unwrap();
    let mut cfg = StoreConfig::new(data_dir);
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let mut gateway = ToolGateway::new(&ws_path, store, HarnessFeatures::ultra_saver());
    gateway.bootstrap_session().unwrap();
    (dir, ws_path, gateway)
}

struct RecordingHost<'a> {
    inner: &'a mut dyn RunCodeHost,
    calls: Arc<Mutex<Vec<String>>>,
    deny_mutations: bool,
}

impl<'a> RunCodeHost for RecordingHost<'a> {
    fn call_tool(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
    ) -> Result<Value, ToolsError> {
        self.calls.lock().unwrap().push(tool.to_owned());
        if self.deny_mutations && matches!(tool, "h.write" | "write" | "h.edit" | "edit" | "h.bash" | "bash") {
            return Err(ToolsError::PermissionDenied(format!(
                "PERMISSION_DENIED: policy forbids unapproved '{tool}'"
            )));
        }
        self.inner.call_tool(tool, args, cancel)
    }
}

#[test]
fn lazy_start_warm_reuse_and_wakeup_latency() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    assert_eq!(runner.spawn_count(), 0);
    assert_eq!(runner.runner_pid(), None);

    // First call lazily starts runner
    let first = runner
        .exec("w12-lazy-1", "return 2 + 3;", None, None, &mut gw)
        .unwrap();
    assert!(first.ok);
    assert_eq!(first.value, Value::from(5));
    assert!(!first.reused_warm_process);
    assert_eq!(runner.spawn_count(), 1);
    let pid1 = first.runner_pid;
    assert!(pid1 > 0);

    // Warm ping + exec samples
    let ping_us = runner.ping_micros().unwrap();
    let mut exec_wall_ms = Vec::new();
    for i in 0..5 {
        let out = runner
            .exec(&format!("w12-warm-{i}"), &format!("return {i} + 10;"), None, None, &mut gw)
            .unwrap();
        assert!(out.ok);
        assert!(out.reused_warm_process);
        assert_eq!(out.runner_pid, pid1);
        assert_eq!(out.value, Value::from(i + 10));
        exec_wall_ms.push(out.wall_ms);
    }
    assert_eq!(runner.spawn_count(), 1);
    let avg_ms = exec_wall_ms.iter().sum::<u64>() as f64 / exec_wall_ms.len() as f64;
    eprintln!(
        "[W12] Rust->Node warm ping={}us, warm exec avg={:.2}ms, samples={:?}",
        ping_us, avg_ms, exec_wall_ms
    );
}

#[test]
fn vm_context_isolation_across_calls() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let r1 = runner
        .exec(
            "iso-1",
            r#"
                globalThis.leakedState = "top-secret";
                var varLeak = 42;
                Object.prototype.protoLeak = "polluted";
                return { ok: true, leaked: globalThis.leakedState };
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r1.ok);
    assert_eq!(r1.value["leaked"], "top-secret");

    let r2 = runner
        .exec(
            "iso-2",
            r#"
                return {
                    globalType: typeof globalThis.leakedState,
                    bareType: typeof leakedState,
                    varType: typeof varLeak,
                    protoClean: ({}).protoLeak === undefined,
                };
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r2.ok);
    assert_eq!(r2.value["globalType"], "undefined");
    assert_eq!(r2.value["bareType"], "undefined");
    assert_eq!(r2.value["varType"], "undefined");
    assert_eq!(r2.value["protoClean"], true);
}

#[test]
fn gateway_ipc_read_grep_glob_edit_write_and_boundaries() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let outside_path = ws.parent().unwrap().join("outside.txt");
    fs::write(&outside_path, "FORBIDDEN
").unwrap();
    fs::write(ws.join("alpha.txt"), "line1
line2
line3
").unwrap();

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "gw-1",
            r#"
                const r = await h.read("alpha.txt");
                const e = await h.edit("alpha.txt", [
                    { start: 2, end: 2, old_anchor: "line2", new_text: "line2-edited" }
                ], { expected_rev: r.rev_short });
                const w = await h.write("sub/beta.txt", "hello-beta\n");
                const g = await h.grep("line2-edited");
                const gl = await h.glob("**/*.txt");
                let escaped = null;
                try {
                    await h.read("../outside.txt");
                } catch (err) {
                    escaped = err.code;
                }
                let stale = null;
                try {
                    await h.edit("alpha.txt", [
                        { start: 1, end: 1, old_anchor: "line1", new_text: "x" }
                    ], { expected_rev: r.rev_short });
                } catch (err) {
                    stale = err.code;
                }
                return {
                    beforeContent: r.content,
                    afterRev: e.after_rev_short,
                    writtenPath: w.path,
                    grepTotal: g.total_matches,
                    globFiles: gl.files,
                    escaped,
                    stale,
                };
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    let report = gw.commit_batch().unwrap();
    assert!(out.ok, "unexpected failure: {:?}", out.error);
    assert_eq!(out.value["grepTotal"], 1);
    assert_eq!(out.value["escaped"], "PATH_ESCAPE");
    assert_eq!(out.value["stale"], "STALE_REVISION");
    let glob_files = out.value["globFiles"].as_array().unwrap();
    assert!(glob_files.iter().any(|v| v == "alpha.txt"));
    assert!(glob_files.iter().any(|v| v == "sub/beta.txt"));
    assert_eq!(report.changes.len(), 2);
    assert_eq!(
        fs::read_to_string(ws.join("alpha.txt")).unwrap(),
        "line1
line2-edited
line3
"
    );
    assert_eq!(
        fs::read_to_string(ws.join("sub/beta.txt")).unwrap(),
        "hello-beta
"
    );
}

#[test]
fn late_timers_and_promises_are_revoked_after_return() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut host = RecordingHost {
        inner: &mut gw,
        calls: Arc::clone(&calls),
        deny_mutations: false,
    };
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let out = runner
        .exec(
            "late-1",
            r#"
                setTimeout(() => { h.write("late1.txt", "should-not-write"); }, 15);
                setInterval(() => { h.write("late2.txt", "should-not-write"); }, 10);
                new Promise((resolve) => setTimeout(resolve, 20))
                    .then(() => h.write("late3.txt", "should-not-write"));
                return "done-fast";
            "#,
            None,
            None,
            &mut host,
        )
        .unwrap();
    assert!(out.ok);
    assert_eq!(out.value, "done-fast");
    thread::sleep(Duration::from_millis(120));
    assert!(calls.lock().unwrap().is_empty(), "expected zero late IPC calls");
    assert!(!ws.join("late1.txt").exists());
    assert!(!ws.join("late2.txt").exists());
    assert!(!ws.join("late3.txt").exists());
}

#[test]
fn permission_denied_from_gateway_propagates_to_js_and_blocks_write() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    fs::write(ws.join("keep.txt"), "ORIGINAL
").unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut host = RecordingHost {
        inner: &mut gw,
        calls: Arc::clone(&calls),
        deny_mutations: true,
    };
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let out = runner
        .exec(
            "perm-1",
            r#"
                const r = await h.read("keep.txt");
                await h.write("blocked.txt", "forbidden", { force: true });
                return r.content;
            "#,
            None,
            None,
            &mut host,
        )
        .unwrap();
    assert!(!out.ok);
    let err = out.error.unwrap();
    assert_eq!(err.code, "PERMISSION_DENIED");
    assert!(err.message.contains("PERMISSION_DENIED"));
    assert!(!ws.join("blocked.txt").exists());
}

#[test]
fn cancel_token_kills_runner_process_tree_and_respawns_on_next_call() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let runner = Arc::new(Mutex::new(RunCodeRunner::new(RunCodeConfig::default())));

    // Warm up first to observe original PID
    let old_pid = runner.lock().unwrap().warm_up().unwrap();
    assert!(is_process_alive(old_pid));

    let cancel = CancelToken::new();
    let cancel_bg = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        cancel_bg.cancel();
    });

    let err = runner
        .lock()
        .unwrap()
        .exec(
            "cancel-tree-1",
            r#"
                await new Promise(() => {});
            "#,
            Some(10_000),
            Some(cancel),
            &mut gw,
        )
        .unwrap_err();
    assert!(
        matches!(err, ToolsError::Cancelled(_)),
        "expected Cancelled error, got {err:?}"
    );

    // Wait briefly for OS process table teardown, verify old runner PID is dead
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while is_process_alive(old_pid) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !is_process_alive(old_pid),
        "runner PID {old_pid} must be terminated on cancellation"
    );

    // Next call transparently respawns a new runner
    let next = runner
        .lock()
        .unwrap()
        .exec("cancel-after-1", "return 'recovered';", None, None, &mut gw)
        .unwrap();
    assert!(next.ok);
    assert_eq!(next.value, "recovered");
    assert_ne!(next.runner_pid, old_pid);
    assert_eq!(runner.lock().unwrap().spawn_count(), 2);
}

#[test]
fn crash_recovery_respawns_runner_and_mcp_skill_explicitly_unsupported() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let pid1 = runner.warm_up().unwrap();
    // Simulate unexpected crash of the runner process
    #[cfg(windows)]
    {
        let _ = harness_tools::terminate_process_tree_toolhelp(
            pid1,
            1,
            std::time::Instant::now() + Duration::from_secs(2),
        );
    }
    thread::sleep(Duration::from_millis(80));

    let res = runner
        .exec(
            "crash-rec-1",
            r#"
                let mcpErr = null;
                let skillErr = null;
                try { await h.mcp_call("srv", "tool", {}); } catch (e) { mcpErr = e.code; }
                try { await h.read_skill("demo"); } catch (e) { skillErr = e.code; }
                return { mcpErr, skillErr };
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(res.ok);
    assert_eq!(res.value["mcpErr"], "CAPABILITY_UNSUPPORTED");
    assert_eq!(res.value["skillErr"], "CAPABILITY_UNSUPPORTED");
    assert_ne!(res.runner_pid, pid1);
    assert_eq!(runner.spawn_count(), 2);
}


#[test]
fn overall_timeout_aborts_inflight_bash_job_and_prevents_late_write() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let start = std::time::Instant::now();
    let res = runner.exec(
        "to-bash-1",
        r#"
            return await h.bash(
                "Start-Sleep -Seconds 3; Set-Content -LiteralPath late.txt -Value late",
                { shell: "power_shell", timeout_ms: 10000 }
            );
        "#,
        Some(500),
        None,
        &mut gw,
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "expected overall timeout ~500ms, took {elapsed:?}"
    );
    match res {
        Ok(out) => {
            assert!(!out.ok);
            assert_eq!(out.error.as_ref().map(|e| e.code.as_str()), Some("TIMEOUT"));
        }
        Err(ToolsError::RunCode { code, .. }) => {
            assert_eq!(code, "TIMEOUT");
        }
        Err(other) => panic!("expected TIMEOUT, got {other:?}"),
    }

    // Wait past the original 3s sleep to prove JobObject killed powershell and late.txt is never created
    thread::sleep(Duration::from_millis(3200));
    assert!(
        !ws.join("late.txt").exists(),
        "late.txt must not be created after run_code timeout aborted bash"
    );

    // Runner stays usable (or respawns cleanly) for subsequent calls
    let after = runner
        .exec("to-bash-after", "return 'ok-after-timeout';", Some(2000), None, &mut gw)
        .unwrap();
    assert!(after.ok);
    assert_eq!(after.value, "ok-after-timeout");
}

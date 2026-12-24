use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_tools::{
    is_process_alive, BatchOptions, CancelToken, RunCodeConfig, RunCodeHost, RunCodeRunner, ToolGateway, ToolsError,
};
use harness_types::HarnessFeatures;
use serde_json::Value;
use tempfile::TempDir;

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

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
    fn call_tool(&mut self, tool: &str, args: Value, cancel: Option<CancelToken>) -> Result<Value, ToolsError> {
        self.calls.lock().unwrap().push(tool.to_owned());
        if self.deny_mutations && matches!(tool, "h.write" | "write" | "h.edit" | "edit" | "h.bash" | "bash") {
            return Err(ToolsError::PermissionDenied(format!("PERMISSION_DENIED: policy forbids unapproved '{tool}'")));
        }
        self.inner.call_tool(tool, args, cancel)
    }
}

/// A runner that runs `first` before it becomes the real one.
fn runner_after(dir: &TempDir, first: &str) -> RunCodeConfig {
    let real = harness_tools::run_code::resolve_runner_script(None).unwrap();
    let real = serde_json::to_string(&harness_process::path_for_node(&real)).unwrap();
    let script = dir.path().join("runner-after.mjs");
    let code =
        format!("import {{ pathToFileURL }} from \"node:url\";\n{first}\nawait import(pathToFileURL({real}).href);\n");
    fs::write(&script, code).unwrap();
    RunCodeConfig { runner_script: Some(script), ..RunCodeConfig::default() }
}

#[test]
fn a_slow_start_does_not_count_against_the_time_of_the_program() {
    let (dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(runner_after(&dir, "await new Promise(r => setTimeout(r, 4000));"));
    let res = runner.exec("slow-start", "return 'ran'", Some(2_000), None, &mut gw).unwrap();
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(res.value, Value::from("ran"));
}

#[test]
fn a_runner_that_never_starts_says_that_nothing_ran() {
    let (dir, ws, mut gw) = new_gateway_harness();
    let config = runner_after(&dir, "await new Promise(() => setInterval(() => {}, 1000));");
    let mut runner = RunCodeRunner::new(RunCodeConfig { startup_timeout: Duration::from_secs(1), ..config });
    let code = "await h.write('ran.txt', 'x')";
    let error = runner.exec("no-start", code, Some(30_000), None, &mut gw).unwrap_err().to_string();
    // "TIMEOUT" would let the caller add its advice for programs that take too long.
    assert!(error.starts_with("RUNNER_NOT_STARTED: ") && !error.contains("TIMEOUT"), "{error}");
    assert!(error.contains("nothing of this program ran") && error.contains("send the same call again"), "{error}");
    assert!(!ws.join("ran.txt").exists());
}

#[test]
fn half_an_emoji_in_logs_value_or_arguments_does_not_lose_the_result() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let code = r#"
        const half = "ok 😀".slice(0, 4);
        console.log(half);
        await h.write("half.txt", half);
        return { [half]: half };
    "#;
    let res = runner.exec("half-emoji", code, Some(20_000), None, &mut gw).unwrap();
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(res.logs, ["ok \u{FFFD}"]);
    assert_eq!(res.value, serde_json::json!({ "ok \u{FFFD}": "ok \u{FFFD}" }));
    assert_eq!(fs::read_to_string(ws.join("half.txt")).unwrap(), "ok \u{FFFD}");
}

#[test]
fn code_left_waiting_when_a_script_returns_is_reported_to_the_model() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    fs::write(ws.join("a.txt"), "original").unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let code = r#"["a.txt"].forEach(async (f) => { await h.read(f); await h.write(f, "changed", { force: true }); }); return "done";"#;
    let res = runner.exec("not-awaited", code, Some(20_000), None, &mut gw).unwrap();
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "original");
    assert_eq!(res.logs.len(), 1, "{:?}", res.logs);
    assert!(res.logs[0].starts_with("[warning] 1 h.* call(s) were still running"), "{:?}", res.logs);
}

#[test]
fn an_unreadable_runner_line_fails_the_call_at_once_not_at_the_deadline() {
    let (dir, _ws, mut gw) = new_gateway_harness();
    let script = dir.path().join("runner.mjs");
    fs::write(
        &script,
        r#"
        import readline from "node:readline";
        console.log("stray output is ignored");
        console.log(JSON.stringify({ type: "ready" }));
        readline.createInterface({ input: process.stdin }).on("line", () =>
            console.log('{"type":"exec_result","call_id":"bad-line","ok":true,"value":"\\ud83d"}'));
    "#,
    )
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig { runner_script: Some(script), ..RunCodeConfig::default() });
    let started = std::time::Instant::now();
    let err = runner.exec("bad-line", "return 1;", Some(20_000), None, &mut gw).unwrap_err();
    assert!(err.to_string().contains("not valid JSON"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(!runner.is_running());
}

#[test]
fn lazy_start_warm_reuse_and_wakeup_latency() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    assert_eq!(runner.spawn_count(), 0);
    assert_eq!(runner.runner_pid(), None);

    // First call lazily starts runner
    let first = runner.exec("w12-lazy-1", "return 2 + 3;", None, None, &mut gw).unwrap();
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
        let out = runner.exec(&format!("w12-warm-{i}"), &format!("return {i} + 10;"), None, None, &mut gw).unwrap();
        assert!(out.ok);
        assert!(out.reused_warm_process);
        assert_eq!(out.runner_pid, pid1);
        assert_eq!(out.value, Value::from(i + 10));
        exec_wall_ms.push(out.wall_ms);
    }
    assert_eq!(runner.spawn_count(), 1);
    let avg_ms = exec_wall_ms.iter().sum::<u64>() as f64 / exec_wall_ms.len() as f64;
    eprintln!("[W12] Rust->Node warm ping={}us, warm exec avg={:.2}ms, samples={:?}", ping_us, avg_ms, exec_wall_ms);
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
    fs::write(
        &outside_path,
        "FORBIDDEN
",
    )
    .unwrap();
    fs::write(
        ws.join("alpha.txt"),
        "line1
line2
line3
",
    )
    .unwrap();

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
                    grepTotal: g.returned_count,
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

#[cfg(unix)]
#[test]
fn unix_run_code_edit_preserves_executable_mode() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("script.sh");
    write_executable_script(&path, "#!/bin/sh\nprintf 'before'\n");

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-edit",
            r#"
                const script = await h.read("script.sh");
                return await h.edit("script.sh", [
                    { start: 2, end: 2, old_anchor: "before", new_text: "after" }
                ], { expected_rev: script.rev_short });
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    let report = gw.commit_batch().unwrap();
    assert_eq!(report.changes.len(), 1);
    assert!(!report.changes[0].is_unchanged());
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o755);
    let output = std::process::Command::new(&path).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"after");

    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o755);
    assert_eq!(fs::read_to_string(&path).unwrap(), "#!/bin/sh\nprintf 'before'\n");
}

#[cfg(unix)]
#[test]
fn unix_run_code_write_keeps_private_mode_and_new_file_defaults() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("private.txt");
    fs::write(&path, "before").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let default = ws.join("default.txt");
    fs::write(&default, "control").unwrap();

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-write",
            r#"
                const file = await h.read("private.txt");
                await h.write("private.txt", "after", { expected_rev: file.rev_short });
                await h.write("new.txt", "new");
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(gw.commit_batch().unwrap().changes.len(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), "after");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::metadata(ws.join("new.txt")).unwrap().permissions(), fs::metadata(default).unwrap().permissions());
}

#[cfg(unix)]
#[test]
fn unix_run_code_unchanged_edit_does_not_replace_or_chmod_the_file() {
    use std::os::unix::fs::MetadataExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("script.sh");
    write_executable_script(&path, "#!/bin/sh\nprintf 'same'\n");
    let stamp = |path: &std::path::Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.ino(), meta.mode(), meta.modified().unwrap(), meta.ctime(), meta.ctime_nsec())
    };
    let before = stamp(&path);

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-noop",
            r#"
                const script = await h.read("script.sh");
                return await h.edit("script.sh", [
                    { start: 2, end: 2, old_anchor: "same", new_text: "same" }
                ], { expected_rev: script.rev_short });
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    let report = gw.commit_batch().unwrap();
    assert_eq!(report.changes.len(), 1);
    assert!(report.changes[0].is_unchanged());
    assert_eq!(stamp(&path), before);

    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!(stamp(&path), before);
}

#[test]
fn late_timers_and_promises_are_revoked_after_return() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut host = RecordingHost { inner: &mut gw, calls: Arc::clone(&calls), deny_mutations: false };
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
    fs::write(
        ws.join("keep.txt"),
        "ORIGINAL
",
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut host = RecordingHost { inner: &mut gw, calls: Arc::clone(&calls), deny_mutations: true };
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
    assert!(matches!(err, ToolsError::Cancelled(_)), "expected Cancelled error, got {err:?}");

    // Wait briefly for OS process table teardown, verify old runner PID is dead
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while is_process_alive(old_pid) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!is_process_alive(old_pid), "runner PID {old_pid} must be terminated on cancellation");

    // Next call transparently respawns a new runner
    let next = runner.lock().unwrap().exec("cancel-after-1", "return 'recovered';", None, None, &mut gw).unwrap();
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
    #[cfg(any(windows, unix))]
    {
        let _ = harness_tools::terminate_process_tree_toolhelp(
            pid1,
            1,
            std::time::Instant::now() + Duration::from_secs(30),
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

#[cfg(unix)]
#[test]
fn unix_bash_auto_captures_output_and_times_out_background_child() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let code = r#"
        const ok = await h.bash('test -n "${BASH_VERSION:?}" && printf "stdout\n"; printf "stderr\n" >&2');
        const slow = await h.bash('(echo child-ready; sleep 2; echo late > escaped.txt) & wait', {timeout_ms: 200});
        return {ok, slow};
    "#;
    let out = runner.exec("unix-bash", code, Some(5000), None, &mut gw).unwrap();
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.value["ok"]["status"], "succeeded");
    assert_eq!(out.value["ok"]["output"], "stdout\nstderr");
    assert_eq!(out.value["slow"]["status"], "timed_out");
    assert_eq!(out.value["slow"]["stdout"], "child-ready\n");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!ws.join("escaped.txt").exists());
}

#[test]
fn nested_bash_keeps_its_own_hard_limit_and_returns_a_command_result() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let (cmd, shell) = if cfg!(windows) {
        ("Start-Sleep -Seconds 2; Set-Content nested-late.txt late", "power_shell")
    } else {
        ("sleep 2; echo late > nested-late.txt", "sh")
    };
    let script = format!(
        "const nested = await h.bash({}, {{shell:{}, timeout_ms:150}}); return {{nested, still_running:true}};",
        serde_json::json!(cmd),
        serde_json::json!(shell)
    );
    let outcome = runner.exec("nested-hard-only", &script, Some(8000), None, &mut gw).unwrap();
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(outcome.value["nested"]["status"], "timed_out");
    assert_eq!(outcome.value["nested"]["timed_out"], true);
    // The existing BashResult has a foreground tracking ID, not a promotion receipt.
    assert!(outcome.value["nested"]["job_id"].is_string());
    assert!(outcome.value["nested"].get("background").is_none());
    assert_eq!(outcome.value["still_running"], true);
    assert!(!ws.join("nested-late.txt").exists());
}

#[test]
fn overall_timeout_aborts_inflight_bash_job_and_prevents_late_write() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // The clock below is for the timeout, not for the start of the runner.
    runner.exec("to-bash-warm", "return 1;", None, None, &mut gw).unwrap();
    fs::write(
        ws.join("slow.cjs"),
        "const fs = require('node:fs');
         fs.writeFileSync('pid.txt', String(process.pid));
         setTimeout(() => fs.writeFileSync('late.txt', 'late'), 30000);",
    )
    .unwrap();

    let start = std::time::Instant::now();
    let script = "return await h.bash('node slow.cjs', {timeout_ms:60000});";
    let res = runner.exec("to-bash-1", script, Some(3000), None, &mut gw);
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(20), "must return at the 3 s timeout, not after the command: {elapsed:?}");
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

    let pid = fs::read_to_string(ws.join("pid.txt")).expect("the command ran before the timeout").parse().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    while is_process_alive(pid) {
        assert!(std::time::Instant::now() < deadline, "the timeout must end the process tree of the command");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!ws.join("late.txt").exists(), "late.txt must not be created after run_code timeout aborted bash");

    // Runner stays usable (or respawns cleanly) for subsequent calls
    let after = runner.exec("to-bash-after", "return 'ok-after-timeout';", Some(2000), None, &mut gw).unwrap();
    assert!(after.ok);
    assert_eq!(after.value, "ok-after-timeout");
}

#[test]
fn evidence_slice_in_run_code_covers_range_bounds_clip_acl_corruption_truncation_and_utf8() {
    use harness_tools::{BashOptions, BashShell};

    let (dir, _ws_path, mut gw_a) = new_gateway_harness();
    let store = Store::open({
        let mut cfg = StoreConfig::new(dir.path().join("data"));
        cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        cfg
    })
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // 1. Run bash in Session A producing multi-byte UTF-8 output and test exact range + UTF-8 boundary + BlobRef / blake3 string
    let r1 = runner
        .exec(
            "ev-slice-1",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const fullByObj = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 100 });
                // "alpha-" is 6 bytes, "你" is 6..9, "好" is 9..12. limit: 8 from offset 0 lands inside "你", so snaps to 6 ("alpha-").
                const s1 = await h.evidence_slice({ ref: b.output_ref.blake3, offset: 0, limit: 8 });
                const s2 = await h.evidence_slice({ ref: s1.ref, offset: s1.offset + s1.len, limit: 7 });
                const s3 = await h.evidence_slice({ ref: s1.ref, offset: s2.offset + s2.len, limit: 100 });
                let oobCode = null;
                let oobMsg = null;
                try {
                    await h.evidence_slice({ ref: b.output_ref, offset: fullByObj.total_len, limit: 10 });
                } catch (e) {
                    oobCode = e.code;
                    oobMsg = e.message;
                }
                return { ref: b.output_ref, fullByObj, s1, s2, s3, oobCode, oobMsg };
            "#
            .replace("__BASH_FIXTURE__", if cfg!(windows) { "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('alpha-你好世界-omega')" } else { "printf '%s' 'alpha-你好世界-omega'" })
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r1.ok, "ev-slice-1 failed: {:?}", r1.error);
    assert_eq!(r1.value["fullByObj"]["text"], "alpha-你好世界-omega");
    assert_eq!(r1.value["fullByObj"]["eof"], true);
    assert_eq!(r1.value["fullByObj"]["truncated"], false);
    assert_eq!(r1.value["fullByObj"]["clipped"], false);
    assert_eq!(r1.value["fullByObj"]["content_type"], "text/plain; charset=utf-8");
    assert_eq!(r1.value["s1"]["text"], "alpha-");
    assert_eq!(r1.value["s1"]["len"], 6);
    assert_eq!(r1.value["s1"]["eof"], false);
    assert_eq!(r1.value["s2"]["text"], "你好");
    assert_eq!(r1.value["s2"]["offset"], 6);
    assert_eq!(r1.value["s2"]["len"], 6);
    assert_eq!(r1.value["s3"]["text"], "世界-omega");
    assert_eq!(r1.value["s3"]["eof"], true);
    assert_eq!(r1.value["oobCode"], "INVALID_ARGUMENT");
    assert!(r1.value["oobMsg"].as_str().unwrap().contains("OUT_OF_BOUNDS"));

    let sess_a_blob_hash = r1.value["ref"]["blake3"].as_str().unwrap().to_owned();

    // 2. Truncated bash capture (max_capture_bytes = 24) -> truncated: true in evidence_slice
    let trunc_bash = gw_a
        .bash(
            "echo 0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
            BashOptions { shell: BashShell::Auto, max_capture_bytes: Some(24), ..BashOptions::default() },
        )
        .unwrap();
    assert!(trunc_bash.stdout_truncated);
    let trunc_ref = trunc_bash.output_ref.unwrap();
    let r_trunc = runner
        .exec(
            "ev-slice-trunc",
            &format!(r#"return await h.evidence_slice({{ ref: "{}", offset: 0, limit: 64 }});"#, trunc_ref.blake3),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_trunc.ok, "ev-slice-trunc failed: {:?}", r_trunc.error);
    assert_eq!(r_trunc.value["truncated"], true);

    // 3. Cross-session isolation: Session B cannot read Session A's evidence ref, and error doesn't leak existence
    let ws_b = dir.path().join("workspace_b");
    fs::create_dir_all(&ws_b).unwrap();
    let mut gw_b = ToolGateway::new(&ws_b, store.clone(), HarnessFeatures::ultra_saver());
    gw_b.bootstrap_session().unwrap();
    let r_cross = runner
        .exec(
            "ev-slice-cross",
            &format!(
                r#"
                    let crossErr = null;
                    let missingErr = null;
                    try {{
                        await h.evidence_slice({{ ref: "{sess_a_blob_hash}", offset: 0, limit: 16 }});
                    }} catch (e) {{
                        crossErr = {{ code: e.code, message: e.message }};
                    }}
                    try {{
                        await h.evidence_slice({{ ref: "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", offset: 0, limit: 16 }});
                    }} catch (e) {{
                        missingErr = {{ code: e.code, message: e.message }};
                    }}
                    return {{ crossErr, missingErr }};
                "#
            ),
            Some(5000),
            None,
            &mut gw_b,
        )
        .unwrap();
    assert!(r_cross.ok);
    assert_eq!(r_cross.value["crossErr"]["code"], "PERMISSION_DENIED");
    assert_eq!(
        r_cross.value["crossErr"], r_cross.value["missingErr"],
        "cross-session rejection must not leak whether the blob exists"
    );

    // 4. Limit > 8192 clipped to 8192 (clipped: true) and disk blob corruption / deletion error
    let r_big = runner
        .exec(
            "ev-slice-big",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const s = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 16384 });
                return { ref: b.output_ref, slice: s };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) { "[Console]::Write('X' * 40000)" } else { "printf '%040000d' 0 | tr '0' X" },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_big.ok, "ev-slice-big failed: {:?}", r_big.error);
    assert_eq!(r_big.value["slice"]["clipped"], true);
    assert_eq!(r_big.value["slice"]["len"], 8192);
    assert_eq!(r_big.value["slice"]["total_len"], 40000);
    assert_eq!(r_big.value["slice"]["eof"], false);

    let big_hash = r_big.value["ref"]["blake3"].as_str().unwrap().to_owned();
    let blob_file = dir.path().join("data").join("blobs").join(&big_hash);
    assert!(blob_file.exists());
    fs::write(&blob_file, "Y".repeat(40000)).unwrap();

    let r_corrupt = runner
        .exec(
            "ev-slice-corrupt",
            &format!(
                r#"
                    try {{
                        await h.evidence_slice({{ ref: "{big_hash}", offset: 0, limit: 64 }});
                        return {{ failed: false }};
                    }} catch (e) {{
                        return {{ failed: true, code: e.code, message: e.message }};
                    }}
                "#
            ),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_corrupt.ok);
    assert_eq!(r_corrupt.value["failed"], true);
    assert!(r_corrupt.value["message"].as_str().unwrap().contains("EVIDENCE_BLOB_CORRUPTED"));

    fs::remove_file(&blob_file).unwrap();
    let r_deleted = runner
        .exec(
            "ev-slice-deleted",
            &format!(
                r#"
                    try {{
                        await h.evidence_slice({{ ref: "{big_hash}", offset: 0, limit: 64 }});
                        return {{ failed: false }};
                    }} catch (e) {{
                        return {{ failed: true, code: e.code, message: e.message }};
                    }}
                "#
            ),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_deleted.ok);
    assert_eq!(r_deleted.value["failed"], true);
    assert!(r_deleted.value["message"].as_str().unwrap().contains("EVIDENCE_BLOB_MISSING"));
}

#[test]
fn p3_targeted_verify_all_scenarios_baseline_timeout_nomatch_and_evidence_slice() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // Mock pytest script in workspace: inspects selector args to simulate each scenario
    let mock_js = r#"
const args = process.argv.slice(2);
const targets = args.filter(a => a !== "-v");
if (targets.some(t => t.includes("test_sleep"))) {
  setTimeout(() => { console.log("never"); process.exit(0); }, 5000);
} else if (targets.some(t => t.includes("test_nomatch"))) {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 0 items");
  console.log("============================ no tests ran in 0.01s ============================");
  process.exit(5);
} else if (targets.some(t => t.includes("test_new_fail"))) {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 3 items\n");
  console.log("tests\\test_suite.py::test_ok PASSED                                    [ 33%]");
  console.log("tests\\test_suite.py::test_old_fail FAILED                              [ 66%]");
  console.log("tests\\test_suite.py::test_new_fail FAILED                              [100%]\n");
  console.log("================================== FAILURES ===================================");
  console.log("________________________________ test_old_fail ________________________________");
  console.log("E       AssertionError: still failing");
  console.log("tests\\test_suite.py:10: AssertionError");
  console.log("________________________________ test_new_fail ________________________________");
  console.log("E       AssertionError: newly broken");
  console.log("tests\\test_suite.py:20: AssertionError");
  console.log("=========================== short test summary info ===========================");
  console.log("FAILED tests\\test_suite.py::test_old_fail - AssertionError: still failing");
  console.log("FAILED tests\\test_suite.py::test_new_fail - AssertionError: newly broken");
  console.log("========================= 2 failed, 1 passed in 0.04s =========================");
  process.exit(1);
} else if (targets.some(t => t.includes("test_turned_green"))) {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 2 items\n");
  console.log("tests\\test_suite.py::test_ok PASSED                                    [ 50%]");
  console.log("tests\\test_suite.py::test_turned_green PASSED                          [100%]\n");
  console.log("============================== 2 passed in 0.02s ==============================");
  process.exit(0);
} else {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 2 items\n");
  console.log("tests\\test_suite.py::test_a PASSED                                     [ 50%]");
  console.log("tests\\test_suite.py::test_b PASSED                                     [100%]\n");
  console.log("============================== 2 passed in 0.02s ==============================");
  process.exit(0);
}
"#;
    fs::write(ws.join("mock_pytest.js"), mock_js).unwrap();
    if cfg!(windows) {
        fs::write(
            ws.join("pytest.cmd"),
            "@echo off
node mock_pytest.js %*
",
        )
        .unwrap();
    } else {
        #[cfg(unix)]
        write_executable_script(&ws.join("pytest"), "#!/bin/sh\nexec node mock_pytest.js \"$@\"\n");
    }

    // 1. Feature flag off (default): tool not in schema, h.verify_targets rejected, h.bash untouched
    let off_classic = HarnessFeatures::vanilla_classic();
    assert!(!off_classic.targeted_verify);
    let schema_off = tool_surface_for_features(&off_classic);
    assert!(!schema_off["tools"].as_array().unwrap().iter().any(|t| t["name"] == "verify_targets"));

    let off_call = runner
        .exec(
            "p3-off",
            r#"
                try {
                    await h.verify_targets({ targets: ["tests/test_suite.py::test_a"] });
                    return { denied: false };
                } catch (e) {
                    return { denied: true, msg: String(e) };
                }
            "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(off_call.ok);
    assert_eq!(off_call.value["denied"], true);
    assert!(off_call.value["msg"].as_str().unwrap().contains("CAPABILITY_UNSUPPORTED"));

    // 2. Enable targeted_verify: schema includes verify_targets in ClassicTools
    let mut on_classic = off_classic.clone();
    on_classic.targeted_verify = true;
    let schema_on = tool_surface_for_features(&on_classic);
    assert!(schema_on["tools"].as_array().unwrap().iter().any(|t| t["name"] == "verify_targets"));

    let mut feat = gw.features().clone();
    feat.targeted_verify = true;
    gw.set_features(feat);

    let bin = if cfg!(windows) { ".\\pytest.cmd" } else { "./pytest" };

    gw.set_pytest_bin(Some(bin.into()));
    let invalid = gw
        .call_tool(
            "verify_targets",
            serde_json::json!({
                "targets":["tests/test_suite.py::test_a"],"pytest_bin":bin
            }),
        )
        .unwrap_err();
    assert!(invalid.to_string().contains("host's pytest executable"));

    // 3. All passed + unknown baseline + evidence_slice + scope="targeted"
    let pass_res = runner
        .exec(
            "p3-pass",
            r#"
                const res = await h.verify_targets({
                    targets: ["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"]
                });
                const slice = await h.evidence_slice({ ref: res.evidence_ref, offset: 0, limit: 8192 });
                return { res, sliceText: slice.text };
            "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(pass_res.ok, "p3-pass failed: {:?}", pass_res.error);
    let pr = &pass_res.value["res"];
    assert_eq!(pr["status"], "passed");
    assert_eq!(pr["scope"], "targeted");
    assert_eq!(pr["is_full_suite"], false);
    assert!(pr["scope_note"].as_str().unwrap().contains("子集结果"));
    assert_eq!(pr["baseline"], "unknown");
    assert!(pr.get("new_failures").is_none());
    assert!(pr.get("baseline_changes").is_none());
    assert_eq!(pr["passed_targets"], serde_json::json!(["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"]));
    assert_eq!(pr["failed_targets"], serde_json::json!([]));
    assert!(pass_res.value["sliceText"].as_str().unwrap().contains("2 passed in 0.02s"));

    // 4. New failure + baseline still_red preserved (session baseline recorded on gateway)
    gw.set_baseline_failures(Some(vec![
        "tests\\test_suite.py::test_old_fail".to_owned(),
        "tests\\test_suite.py::test_unrun_base".to_owned(),
    ]));
    let new_fail_res = runner
        .exec(
            "p3-new-fail",
            r#"return await h.verify_targets({
                targets: ["tests/test_suite.py::test_ok", "tests/test_suite.py::test_old_fail", "tests/test_suite.py::test_new_fail"]
            });"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(new_fail_res.ok);
    let nf = &new_fail_res.value;
    assert_eq!(nf["status"], "failed");
    assert_eq!(nf["scope"], "targeted");
    assert_eq!(nf["is_full_suite"], false);
    assert_eq!(nf["baseline"], "known");
    assert_eq!(nf["new_failures"], serde_json::json!(["tests/test_suite.py::test_new_fail"]));
    assert_eq!(nf["baseline_changes"]["still_red"], serde_json::json!(["tests/test_suite.py::test_old_fail"]));
    assert_eq!(nf["baseline_changes"]["not_run"], serde_json::json!(["tests/test_suite.py::test_unrun_base"]));
    assert_eq!(nf["baseline_changes"]["turned_green"], serde_json::json!([]));

    // 5. Baseline failure turned green
    let green_res = runner
        .exec(
            "p3-green",
            r#"return await h.verify_targets({
                targets: ["tests/test_suite.py::test_ok", "tests/test_suite.py::test_turned_green"],
                baseline_failures: ["tests/test_suite.py::test_turned_green"]
            });"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(green_res.ok);
    let gr = &green_res.value;
    assert_eq!(gr["status"], "passed");
    assert_eq!(gr["scope"], "targeted");
    assert_eq!(gr["is_full_suite"], false);
    assert_eq!(gr["baseline"], "known");
    assert_eq!(gr["new_failures"], serde_json::json!([]));
    assert_eq!(gr["baseline_changes"]["turned_green"], serde_json::json!(["tests/test_suite.py::test_turned_green"]));

    // 6. Selector no match -> status="no_match" (never marked "passed")
    let nomatch_res = runner
        .exec(
            "p3-nomatch",
            r#"return await h.verify_targets({ targets: ["tests/test_nomatch.py::test_missing"] });"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(nomatch_res.ok);
    assert_eq!(nomatch_res.value["status"], "no_match");
    assert_eq!(nomatch_res.value["scope"], "targeted");
    assert_eq!(nomatch_res.value["is_full_suite"], false);

    // 7. Timeout
    let timeout_res = runner
        .exec(
            "p3-timeout",
            r#"return await h.verify_targets({ targets: ["tests/test_sleep.py::test_slow"], timeout_ms: 150 });"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(timeout_res.ok);
    assert_eq!(timeout_res.value["status"], "timed_out");
    assert_eq!(timeout_res.value["timed_out"], true);
    assert_eq!(timeout_res.value["scope"], "targeted");
    assert_eq!(timeout_res.value["is_full_suite"], false);
}

#[test]
fn strict_targeted_verify_requires_each_exact_pytest_node_to_pass() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut features = HarnessFeatures::ultra_saver();
    features.targeted_verify = true;
    gw.set_features(features);
    fs::write(ws.join("strict-pytest.cjs"), r#"
        const scenario = require('node:fs').readFileSync('scenario.txt', 'utf8');
        const first = 'tests/test_a.py::test_one';
        const second = 'tests/test_a.py::TestCases::test_two[p1]';
        if (scenario === 'timeout') { setTimeout(() => {}, 30000); return; }
        if (scenario === 'no_match') { console.log('collected 0 items'); process.exitCode = 5; return; }
        const report = scenario === 'stderr_only' ? console.error : console.log;
        report('============================= test session starts =============================');
        report('rootdir: ' + process.cwd());
        report('collected 2 items');
        if (scenario !== 'footer_only') {
            report(first + ' PASSED [ 50%]');
            const id = scenario === 'different_case' ? second.replace('[p1]', '[p2]') : second;
            const status = {skipped:'SKIPPED',failed:'FAILED',xfailed:'XFAIL',xpassed:'XPASS'}[scenario] || 'PASSED';
            report(id + ' ' + status + ' [100%]');
            if (scenario === 'conflicting') report(first + ' SKIPPED [100%]');
        }
        if (scenario === 'truncated') {
            report('========================= 2 passed in 0.01s =========================');
            report('x'.repeat(550000));
        } else if (scenario !== 'no_footer') {
            const footer = {skipped:'1 passed, 1 skipped', failed:'1 passed, 1 failed',
                            xfailed:'1 passed, 1 xfailed', xpassed:'1 passed, 1 xpassed'};
            report('========================= ' + (footer[scenario] || '2 passed') + ' in 0.01s =========================');
        }
        if (scenario === 'failed') process.exitCode = 1;
    "#).unwrap();
    let bin = if cfg!(windows) {
        fs::write(ws.join("strict_pytest.cmd"), "@echo off\r\nnode strict-pytest.cjs %*\r\n").unwrap();
        ".\\strict_pytest.cmd"
    } else {
        #[cfg(unix)]
        write_executable_script(&ws.join("strict_pytest"), "#!/bin/sh\nexec node strict-pytest.cjs \"$@\"\n");
        "./strict_pytest"
    };
    gw.set_pytest_bin(Some(bin.into()));
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    for (scenario, status, reason) in [
        ("good", "passed", None),
        ("skipped", "incomplete", Some("not_all_passed")),
        ("xfailed", "incomplete", Some("not_all_passed")),
        ("xpassed", "incomplete", Some("not_all_passed")),
        ("different_case", "incomplete", Some("missing_targets")),
        ("conflicting", "incomplete", Some("not_all_passed")),
        ("footer_only", "incomplete", Some("missing_targets")),
        ("no_footer", "incomplete", Some("output_incomplete")),
        ("truncated", "incomplete", Some("output_incomplete")),
        ("stderr_only", "incomplete", Some("output_incomplete")),
        ("failed", "failed", Some("not_all_passed")),
        ("no_match", "no_match", Some("output_incomplete")),
        ("timeout", "timed_out", Some("output_incomplete")),
    ] {
        fs::write(ws.join("scenario.txt"), scenario).unwrap();
        let options = serde_json::json!({
            "require_exact": true,
            "targets": ["tests/test_a.py::test_one", "tests/test_a.py::TestCases::test_two[p1]"],
            "timeout_ms": if scenario == "timeout" { 400 } else { 5000 },
        });
        let out = runner
            .exec(scenario, &format!("return await h.verify_targets({options});"), Some(10000), None, &mut gw)
            .unwrap();
        assert!(out.ok, "{scenario}: {:?}", out.error);
        assert_eq!(out.value["status"], status, "{scenario}: {}", out.value);
        assert_eq!(out.value["exact"]["incomplete_reason"].as_str(), reason, "{scenario}: {}", out.value);
        assert_eq!(out.value["is_full_suite"], false);
    }

    fs::write(ws.join("scenario.txt"), "skipped").unwrap();
    let opts = serde_json::json!({
        "targets": ["tests/test_a.py::test_one", "tests/test_a.py::TestCases::test_two[p1]"] });
    let legacy =
        runner.exec("legacy", &format!("return await h.verify_targets({opts});"), Some(10000), None, &mut gw).unwrap();
    assert!(legacy.ok);
    assert_eq!(legacy.value["status"], "passed");
    assert!(legacy.value.get("exact").is_none());

    for targets in [vec!["tests/test_a.py"], vec!["tests/test_a.py::test_one", "./tests/test_a.py::test_one"]] {
        let opts = serde_json::json!({ "require_exact": true, "targets": targets });
        let out = runner
            .exec("invalid-target", &format!("return await h.verify_targets({opts});"), Some(10000), None, &mut gw)
            .unwrap();
        assert!(!out.ok, "unexpected success: {}", out.value);
        assert!(out.error.unwrap().message.contains("require_exact"));
    }
}

#[test]
fn p3_72_trace_bundling_off_byte_identical_on_extracts_clamps_and_rejects_outside() {
    use harness_types::features::tool_surface_for_features;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("outside_secret.py");
    fs::write(
        &outside_file,
        "SECRET_TOKEN = 'do-not-leak-outside'
",
    )
    .unwrap();

    fs::create_dir_all(root.join("src")).unwrap();
    let app_src = (1..=12)
        .map(|i| if i == 7 { "    return 1 / 0  # boom_here".to_owned() } else { format!("def line_{i}(): pass") })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("src/app.py"), &app_src).unwrap();

    let combined = format!(
        "Traceback (most recent call last):\n  File \"{}\", line 1, in <module>\n  File \"/usr/lib/python3.11/site-packages/pkg/helper.py\", line 12, in wrap\n  File \"src/app.py\", line 7, in line_7\nZeroDivisionError: division by zero\n",
        outside_file.display().to_string().replace('\\', "/")
    );
    let output_ref = harness_types::BlobRef::from_bytes(combined.as_bytes(), "text/plain; charset=utf-8");
    let raw_fail = serde_json::json!({
        "status": "failed",
        "exit_code": 1,
        "stdout": "",
        "stderr": combined,
        "output": combined,
        "output_ref": output_ref,
        "compressed": false,
        "timed_out": false,
        "cancelled": false,
        "stdout_truncated": false,
        "stderr_truncated": false,
        "stdout_lossy": false,
        "stderr_lossy": false,
        "cleanup_incomplete": false,
    });

    // 1. Flag off (default): byte-identical output and schema
    let mut off = HarnessFeatures::vanilla_classic();
    assert!(!off.trace_bundling);
    let schema_off = tool_surface_for_features(&off);
    let proj_off = harness_tools::project_tool_result_with_context("bash", &raw_fail, &off, Some(root));
    assert_eq!(serde_json::to_vec(proj_off.as_ref()).unwrap(), serde_json::to_vec(&raw_fail).unwrap());

    // 2. Flag on: extracts in-workspace frame with line numbers + rev + evidence_ref,
    //    folds external frame, and rejects outside-workspace path without reading it.
    off.trace_bundling = true;
    let schema_on = tool_surface_for_features(&off);
    assert_eq!(serde_json::to_vec(&schema_off).unwrap(), serde_json::to_vec(&schema_on).unwrap());

    let proj_on = harness_tools::project_tool_result_with_context("bash", &raw_fail, &off, Some(root));
    let bundle = &proj_on["trace_bundle"];
    assert_eq!(bundle["folded_external_frames"], 1);
    assert_eq!(bundle["rejected_outside_frames"], 1);
    assert_eq!(bundle["evidence_ref"]["blake3"], output_ref.blake3);
    let frames = bundle["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["path"], "src/app.py");
    assert_eq!(frames[0]["line"], 7);
    assert_eq!(frames[0]["rev_short"].as_str().unwrap().len(), 8);
    let lines_joined = serde_json::to_string(&frames[0]["lines"]).unwrap();
    assert!(lines_joined.contains("7:     return 1 / 0  # boom_here"), "lines_joined={lines_joined}");
    assert!(!serde_json::to_string(bundle).unwrap().contains("do-not-leak-outside"));

    // 3. Budget limits: max_frames / max_total_lines / max_total_bytes truncation
    let mut many_frames_src = String::new();
    let mut many_trace = String::from("Traceback (most recent call last):\n");
    for i in 1..=20 {
        many_frames_src.push_str(&format!("x_{i} = '{}'\n", "a".repeat(120)));
        many_trace.push_str(&format!("  File \"src/big.py\", line {i}, in fn_{i}\n"));
    }
    fs::write(root.join("src/big.py"), many_frames_src).unwrap();
    let small_opts = harness_tools::TraceBundleOptions {
        max_frames: 2,
        context_radius: 2,
        max_total_lines: 6,
        max_total_bytes: 512,
    };
    let clamped = harness_tools::build_trace_bundle(root, &many_trace, Some(output_ref), &small_opts).unwrap();
    assert!(clamped.truncated);
    assert!(clamped.frames.len() <= 2);
    assert!(clamped.total_lines <= 6);
    assert!(clamped.total_bytes <= 512);
}

#[test]
fn p3_72_trace_bundling_reads_verify_targets_failure_snippet_fields() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("tests")).unwrap();
    let src = (1..=14)
        .map(|i| if i == 12 { "    assert 1 == 2".to_owned() } else { format!("x_{i} = {i}") })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("tests/test_calc.py"), src).unwrap();

    let raw = serde_json::json!({
        "status": "failed",
        "failure_snippets": [{
            "id": "tests/test_calc.py::test_x",
            "path": "tests/test_calc.py",
            "line": 12,
            "snippet": "assert 1 == 2"
        }, {
            "id": "tests/test_calc.py::test_no_line",
            "path": "tests/test_calc.py",
            "snippet": "tests/test_calc.py:1: an assertion string, not a frame"
        }]
    });
    let projected =
        harness_tools::project_trace_bundle("verify_targets", &raw, std::borrow::Cow::Borrowed(&raw), Some(root));
    let frames = projected["trace_bundle"]["frames"].as_array().expect("trace_bundle frames");
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["path"], "tests/test_calc.py");
    assert_eq!(frames[0]["line"], 12);
    assert!(serde_json::to_string(&frames[0]["lines"]).unwrap().contains("assert 1 == 2"));
}

#[test]
fn verify_targets_trace_uses_pytest_cwd_without_rebinding_absolute_locations() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut features = HarnessFeatures::ultra_saver();
    features.targeted_verify = true;
    features.trace_bundling = true;
    gw.set_features(features);
    fs::create_dir_all(ws.join("pkg/tests")).unwrap();
    fs::create_dir_all(ws.join("tests")).unwrap();
    fs::write(ws.join("pkg/tests/test_calc.py"), "assert False  # correct source\n").unwrap();
    fs::write(ws.join("tests/test_calc.py"), "assert True  # unrelated\n").unwrap();
    fs::write(
        ws.join("pkg/report.cjs"),
        r#"
        const path = require('node:path');
        const mode = require('node:fs').readFileSync('mode.txt', 'utf8');
        const here = process.cwd(), file = 'tests/test_calc.py';
        if (mode !== 'missing') console.log('rootdir: ' + (mode === 'parent' ? path.dirname(here) : here));
        console.log('collected 1 item');
        console.log(file + '::test_x FAILED [100%]');
        console.log('========================= FAILURES =========================');
        console.log('_________________________ test_x __________________________');
        console.log('E       assert False');
        console.log((mode === 'absolute' ? path.join(here, file) : file) + ':1: AssertionError');
        console.log('========================= 1 failed in 0.01s =========================');
        process.exitCode = 1;
    "#,
    )
    .unwrap();
    let bin = if cfg!(windows) {
        fs::write(ws.join("pkg/report.cmd"), "@echo off\r\nnode report.cjs %*\r\n").unwrap();
        ".\\report.cmd"
    } else {
        #[cfg(unix)]
        write_executable_script(&ws.join("pkg/report"), "#!/bin/sh\nexec node report.cjs \"$@\"\n");
        "./report"
    };
    gw.set_pytest_bin(Some(bin.into()));
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    for mode in ["nested", "parent", "missing", "absolute"] {
        fs::write(ws.join("pkg/mode.txt"), mode).unwrap();
        let out = runner
            .exec(
                mode,
                r#"return await h.verify_targets({cwd:"pkg", targets:["tests/test_calc.py::test_x"]});"#,
                Some(10000),
                None,
                &mut gw,
            )
            .unwrap();
        assert!(out.ok, "{mode}: {:?}", out.error);
        assert_eq!(out.value["status"], "failed", "{mode}: {}", out.value);
        let frame = &out.value["trace_bundle"]["frames"][0];
        assert_eq!(frame["path"], "pkg/tests/test_calc.py", "{mode}: {}", out.value);
        assert!(frame["lines"].to_string().contains("correct source"), "{mode}: {frame}");
    }
}

#[test]
fn p3_73_proof_carrying_patch_off_byte_identical_on_binds_and_invalidates_on_change() {
    use harness_types::features::tool_surface_for_features;
    let (_dir, root_buf, mut gw) = new_gateway_harness();
    let root = root_buf.as_path();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join("src/mod.py"), "def add(a, b):\n    return a + b\n").unwrap();
    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert True\n").unwrap();

    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("escape.py");
    fs::write(&outside_file, "x = 1\n").unwrap();

    // Fake pytest script
    fs::write(
        root.join("mock_pytest_pp.js"),
        "const fs = require('node:fs');
if (fs.existsSync('mutate_during.txt')) fs.appendFileSync('src/mod.py', '# changed while checking');
console.log('============================= test session starts =============================');
console.log('collected 1 item');
console.log('tests/test_mod.py::test_add PASSED                                       [100%]');
console.log('============================== 1 passed in 0.01s ==============================');
process.exit(0);
",
    )
    .unwrap();
    let bin = if cfg!(windows) {
        fs::write(root.join("pytest_pp.cmd"), "@echo off\r\nnode mock_pytest_pp.js %*\r\n").unwrap();
        ".\\pytest_pp.cmd"
    } else {
        #[cfg(unix)]
        write_executable_script(&root.join("pytest_pp.sh"), "#!/bin/sh\nexec node mock_pytest_pp.js \"$@\"\n");
        "./pytest_pp.sh"
    };

    gw.set_pytest_bin(Some(bin.into()));
    // 1. Flag off: schema byte-identical and h.patch_proof rejected
    let off = HarnessFeatures::vanilla_classic();
    assert!(!off.proof_carrying_patch);
    let schema_off = tool_surface_for_features(&off);
    assert!(!schema_off["tools"].as_array().unwrap().iter().any(|t| t["name"] == "patch_proof"));

    gw.set_features(off.clone());
    let off_call = runner
        .exec(
            "pp-off",
            r#"
                try {
                    await h.patch_proof({ action: "create", paths: ["src/mod.py"] });
                    return { denied: false };
                } catch (e) {
                    return { denied: true, msg: String(e) };
                }
            "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(off_call.ok);
    assert_eq!(off_call.value["denied"], true);
    assert!(off_call.value["msg"].as_str().unwrap().contains("CAPABILITY_UNSUPPORTED"));

    // 2. Flag on: schema includes patch_proof in ClassicTools
    let mut on = HarnessFeatures::vanilla_classic();
    on.targeted_verify = true;
    on.proof_carrying_patch = true;
    let schema_on = tool_surface_for_features(&on);
    assert!(schema_on["tools"].as_array().unwrap().iter().any(|t| t["name"] == "patch_proof"));
    let mut off_cmp = on.clone();
    off_cmp.proof_carrying_patch = false;
    off_cmp.targeted_verify = false;
    assert_eq!(
        serde_json::to_vec(&tool_surface_for_features(&off_cmp)).unwrap(),
        serde_json::to_vec(&schema_off).unwrap()
    );

    // 3. Run verify_targets + create proof + verify proof + invalidate on file change
    gw.set_features(on.clone());
    let res = runner
        .exec(
            "pp-on",
            r#"
                const v = await h.verify_targets({ targets: ["tests/test_mod.py::test_add"],
                    require_exact: true, proof_paths: ["src/mod.py"] });
                const p = await h.patch_proof({ action: "create", paths: ["src/mod.py"], diff_summary: "add impl" });
                const c1 = await h.patch_proof({ action: "verify", patch_id: p.patch_id });
                return { v, p, c1 };
                "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(res.ok, "pp-on failed: {:?}", res.error);
    let proof = &res.value["p"];
    assert_eq!(res.value["v"]["revision"]["state"], "bound");
    assert_eq!(res.value["v"]["revision"]["receipt_id"], proof["receipt_id"]);
    assert_eq!(proof["valid"], true, "v={} proof={}", res.value["v"], proof);
    assert_eq!(proof["verify"]["scope"], "targeted");
    assert_eq!(proof["verify"]["is_full_suite"], false);
    assert_eq!(proof["verify"]["full_suite_verified"], false);
    assert!(proof["unverified_items"].as_array().unwrap().iter().any(|x| x == "full_suite_regression_not_run"));
    assert_eq!(proof["file_versions"][0]["path"], "src/mod.py");
    assert_eq!(proof["file_versions"][1]["path"], "tests/test_mod.py");
    assert!(proof["proof_ref"]["blake3"].as_str().is_some());

    let c1 = &res.value["c1"];
    assert_eq!(c1["valid"], true);
    assert_eq!(c1["version_matches"], true);
    assert_eq!(c1["is_full_suite"], false);
    assert_eq!(c1["full_suite_verified"], false);

    // A new gateway and reopened store must resolve the same session's IDs.
    let (workspace_id, session_id): (String, String) = gw
        .journal()
        .store()
        .read_with(|db| {
            Ok(db.query_row("SELECT workspace_id,id FROM session LIMIT 1", [], |row| Ok((row.get(0)?, row.get(1)?)))?)
        })
        .unwrap();
    drop(gw);
    let mut cfg = StoreConfig::new(_dir.path().join("data"));
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let mut gw = ToolGateway::new(root, store, on);
    gw.set_pytest_bin(Some(bin.into()));
    gw.attach_session(
        harness_types::WorkspaceId::new(workspace_id.clone()),
        harness_types::SessionId::new(session_id.clone()),
    );
    let verify = serde_json::json!({ "action": "verify", "patch_id": proof["patch_id"] });
    assert_eq!(gw.call_tool("patch_proof", verify.clone()).unwrap()["valid"], true);

    // First-time additions count too: no config was present during the check.
    fs::write(root.join("tests/conftest.py"), "# local fixtures").unwrap();
    let added = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(added["valid"], false);
    assert_eq!(added["stale_files"][0]["path"], "tests/conftest.py");
    fs::remove_file(root.join("tests/conftest.py")).unwrap();

    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert False\n").unwrap();
    let stale_test = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(stale_test["valid"], false);
    assert_eq!(stale_test["stale_files"][0]["path"], "tests/test_mod.py");
    fs::remove_file(root.join("tests/test_mod.py")).unwrap();
    let missing_test = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(missing_test["valid"], false);
    assert_eq!(missing_test["stale_files"][0]["reason"], "missing");
    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert True\n").unwrap();

    // Modify file -> proof must become invalid
    fs::write(root.join("src/mod.py"), "def add(a, b):\n    return a + b + 1\n").unwrap();
    let patch_id = proof["patch_id"].as_str().unwrap().to_owned();
    let c2 = gw.call_tool("patch_proof", serde_json::json!({ "action": "verify", "patch_id": patch_id })).unwrap();
    assert_eq!(c2["valid"], false);
    assert_eq!(c2["version_matches"], false);
    assert_eq!(c2["stale_files"][0]["path"], "src/mod.py");
    assert_eq!(c2["stale_files"][0]["reason"], "modified");
    assert!(c2["invalidated_reason"].as_str().unwrap().contains("file_version_changed"));

    // Creating a new proof after editing cannot put the old pass on new bytes.
    let stale_create = gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create", "paths": ["src/mod.py"], "receipt_id": proof["receipt_id"]
            }),
        )
        .unwrap();
    assert_eq!(stale_create["valid"], false);
    assert_eq!(stale_create["file_versions"][0], proof["file_versions"][0]);

    for args in [
        serde_json::json!({ "action": "create", "paths": ["src/mod.py"], "verify_result": res.value["v"] }),
        serde_json::json!({ "action": "verify", "proof": proof }),
        serde_json::json!({ "action": "create", "paths": ["mock_pytest_pp.js"], "receipt_id": proof["receipt_id"] }),
        serde_json::json!({ "action": "verify", "patch_id": "evh_missing" }),
        serde_json::json!({ "action": "create", "paths": ["src/mod.py"], "receipt_id": "evh_missing" }),
    ] {
        assert!(gw.call_tool("patch_proof", args).is_err());
    }

    gw.attach_session(
        harness_types::WorkspaceId::new(workspace_id.clone()),
        harness_types::SessionId::new("other-session"),
    );
    assert!(gw.call_tool("patch_proof", verify).is_err());
    gw.attach_session(harness_types::WorkspaceId::new(workspace_id), harness_types::SessionId::new(session_id));

    fs::write(root.join("mutate_during.txt"), "fixture switch").unwrap();
    let changed = runner
        .exec(
            "proof-changed-during-test",
            r#"
        return await h.verify_targets({targets:["tests/test_mod.py::test_add"],
            require_exact:true, proof_paths:["src/mod.py"]});
    "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(changed.ok, "{:?}", changed.error);
    assert_eq!(changed.value["status"], "incomplete");
    assert_eq!(changed.value["revision"]["state"], "changed");
    assert!(changed.value["revision"].get("receipt_id").is_none());
    assert_eq!(changed.value["revision"]["stale_paths"][0], "src/mod.py");
    assert!(gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create", "paths": ["src/mod.py"]
            })
        )
        .is_err());

    // Outside workspace path must be rejected
    let esc_err = gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create",
                "paths": [outside_file.to_string_lossy().to_string()],
                "receipt_id": proof["receipt_id"]
            }),
        )
        .unwrap_err();
    assert!(
        matches!(
            esc_err,
            ToolsError::PathEscape { .. } | ToolsError::PermissionDenied(_) | ToolsError::InvalidArgument(_)
        ),
        "unexpected error for outside path: {esc_err:?}"
    );
}

#[test]
fn p0b_runner_dedupes_console_and_return_while_preserving_js_semantics_and_rust_parity() {
    let (_dir, root, mut gw) = new_gateway_harness();
    let sample = "first\r\n\r\n  中文: value\nlast\n";
    fs::write(root.join("p0b_sample.txt"), sample).unwrap();

    let (shell, ok_cmd, fail_cmd) = if cfg!(windows) {
        (
            "power_shell",
            "[Console]::WriteLine('build complete'); [Console]::Error.WriteLine('lint notice')",
            "[Console]::WriteLine('failing stdout'); [Console]::Error.WriteLine('failing stderr'); exit 2",
        )
    } else {
        (
            "sh",
            "printf '%s\n' 'build complete'; printf '%s\n' 'lint notice' >&2",
            "printf '%s\n' 'failing stdout'; printf '%s\n' 'failing stderr' >&2; exit 2",
        )
    };

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // 1. B01 + B02 + B06: JS access, Object.keys, spread, explicit JSON.stringify all see raw fields
    let js_sem = runner
        .exec(
            "p0b-rust-b01-b02-b06",
            &format!(
                r#"
                const r = await h.read("p0b_sample.txt");
                const b = await h.bash({ok_cmd:?}, {{ shell: {shell:?} }});
                return {{
                    readContent: r.content,
                    bashArr: [b.stdout, b.stderr, b.output],
                    readHasContentKey: Object.keys(r).includes("content"),
                    bashHasStdoutKey: Object.keys(b).includes("stdout"),
                    bashHasStderrKey: Object.keys(b).includes("stderr"),
                    spreadRead: {{ ...r }},
                    spreadBash: {{ ...b }},
                    explicitJson: JSON.stringify(r),
                }};
                "#
            ),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(js_sem.ok, "js_sem failed: {:?}", js_sem.error);
    assert_eq!(js_sem.value["readContent"], sample);
    assert!(js_sem.value["bashArr"][0].as_str().unwrap().contains("build complete"));
    assert!(js_sem.value["bashArr"][1].as_str().unwrap().contains("lint notice"));
    assert_eq!(js_sem.value["readHasContentKey"], true);
    assert_eq!(js_sem.value["bashHasStdoutKey"], true);
    assert_eq!(js_sem.value["bashHasStderrKey"], true);
    assert_eq!(js_sem.value["spreadRead"]["content"], sample);
    assert!(js_sem.value["spreadBash"]["stdout"].is_string());
    assert!(js_sem.value["spreadBash"]["stderr"].is_string());
    let parsed_explicit: Value = serde_json::from_str(js_sem.value["explicitJson"].as_str().unwrap()).unwrap();
    assert_eq!(parsed_explicit["content"], sample);

    // 2. B03 + B04 + B05: console.log and nested return deduplicate on real Gateway results
    let deduped = runner
        .exec(
            "p0b-rust-b03-b04-b05",
            &format!(
                r#"
                const r = await h.read("p0b_sample.txt");
                const b = await h.bash({ok_cmd:?}, {{ shell: {shell:?} }});
                console.log(r);
                console.log({{ wrapped: b }});
                console.log(b.stdout);
                return {{ directRead: r, nested: [{{ bash: b }}] }};
                "#
            ),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(deduped.ok, "deduped failed: {:?}", deduped.error);
    assert!(deduped.value["directRead"].get("content").is_none());
    assert!(deduped.value["directRead"]["numbered_content"].is_string());
    assert!(deduped.value["nested"][0]["bash"].get("stdout").is_none());
    assert!(deduped.value["nested"][0]["bash"].get("stderr").is_none());
    assert!(deduped.value["nested"][0]["bash"]["output"].is_string());

    assert_eq!(deduped.logs.len(), 3);
    let log0: Value = serde_json::from_str(&deduped.logs[0]).unwrap();
    assert!(log0.get("content").is_none());
    assert!(log0["numbered_content"].is_string());
    let log1: Value = serde_json::from_str(&deduped.logs[1]).unwrap();
    assert!(log1["wrapped"].get("stdout").is_none());
    assert!(log1["wrapped"].get("stderr").is_none());
    assert!(deduped.logs[2].contains("build complete"));

    // 3. B07 + B08: warm reuse isolation, failed bash fail-open, and mutated object fail-open
    let fail_open = runner
        .exec(
            "p0b-rust-b07-b08",
            &format!(
                r#"
                const failed = await h.bash({fail_cmd:?}, {{ shell: {shell:?} }});
                const modified = await h.read("p0b_sample.txt");
                modified.content = "edited in script";
                return {{ failed, modified }};
                "#
            ),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(fail_open.ok, "fail_open failed: {:?}", fail_open.error);
    assert_eq!(fail_open.value["failed"]["status"], "failed");
    assert!(fail_open.value["failed"]["stdout"].as_str().unwrap().contains("failing stdout"));
    assert!(fail_open.value["failed"]["stderr"].as_str().unwrap().contains("failing stderr"));
    assert_eq!(fail_open.value["modified"]["content"], "edited in script");

    // 4. Rust project_tool_result vs Node model_view.mjs parity on identical fixtures
    let combined = "build complete\nlint notice";
    let bash_ref = harness_types::BlobRef::from_bytes(combined.as_bytes(), "text/plain; charset=utf-8");
    let fixtures = [
        (
            "h.read",
            serde_json::json!({
                "path": "sample.rs", "start_line": 3, "end_line": 6, "total_lines": 8,
                "content": "first\r\n\r\n  中文: value\nlast", "rev_short": "12345678",
                "numbered_content": "3: first\n4: \n5:   中文: value\n6: last"
            }),
        ),
        (
            "h.read",
            serde_json::json!({
                "path": "bare-cr.rs", "start_line": 1, "end_line": 1, "total_lines": 1,
                "content": "last\r", "rev_short": "12345678", "numbered_content": "1: last"
            }),
        ),
        (
            "h.read",
            serde_json::json!({
                "path": "outline.rs", "start_line": 1, "end_line": 1, "total_lines": 1,
                "content": "", "rev_short": "12345678", "numbered_content": "1: fn a()"
            }),
        ),
        (
            "h.bash",
            serde_json::json!({
                "job_id": "j1", "status": "succeeded", "exit_code": 0, "compressed": false,
                "timed_out": false, "cancelled": false, "stdout_truncated": false, "stderr_truncated": false,
                "stdout_lossy": false, "stderr_lossy": false, "cleanup_incomplete": false,
                "stdout": "build complete\r\n", "stderr": "lint notice\n",
                "output": "build complete\nlint notice\n[warning: w1]",
                "warnings": ["w1"],
                "output_ref": bash_ref
            }),
        ),
        (
            "h.bash",
            serde_json::json!({
                "job_id": "j2", "status": "failed", "exit_code": 1, "compressed": false,
                "timed_out": false, "cancelled": false, "stdout_truncated": false, "stderr_truncated": false,
                "stdout_lossy": false, "stderr_lossy": false, "cleanup_incomplete": false,
                "stdout": "build complete\r\n", "stderr": "lint notice\n",
                "output": "err",
                "output_ref": bash_ref
            }),
        ),
        (
            "h.bash",
            serde_json::json!({
                "job_id": "j3", "status": "succeeded", "exit_code": 0, "compressed": false,
                "timed_out": false, "cancelled": false, "stdout_truncated": true, "stderr_truncated": false,
                "stdout_lossy": false, "stderr_lossy": false, "cleanup_incomplete": false,
                "stdout": "build complete\r\n", "stderr": "lint notice\n",
                "output": combined,
                "output_ref": bash_ref
            }),
        ),
        ("h.read", serde_json::json!(null)),
        ("h.bash", serde_json::json!([1, 2, 3])),
    ];

    let rust_projected: Vec<Value> =
        fixtures.iter().map(|(tool, val)| harness_tools::project_tool_result(tool, val).into_owned()).collect();

    let model_view_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runners/run-code/model_view.mjs");
    let model_view_url = format!("file:///{}", model_view_path.to_string_lossy().replace('\\', "/"));
    let fixtures_json = serde_json::to_string(
        &fixtures.iter().map(|(t, v)| serde_json::json!({ "tool": t, "val": v })).collect::<Vec<_>>(),
    )
    .unwrap();
    let node_script = format!(
        "import {{ projectToolResult }} from {url:?}; const items = JSON.parse(process.argv[1]); console.log(JSON.stringify(items.map(x => projectToolResult(x.tool, x.val))));",
        url = model_view_url
    );
    let output = std::process::Command::new("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(&node_script)
        .arg(&fixtures_json)
        .output()
        .expect("run node parity check");
    assert!(output.status.success(), "node parity script failed: {}", String::from_utf8_lossy(&output.stderr));
    let node_projected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(node_projected, rust_projected);
}

#[test]
fn p1a_evidence_handle_tail_utf8_bare_blake3_rejected_fail_open_in_run_code() {
    let (dir, ws_path, mut gw) = new_gateway_harness();
    fs::write(
        ws_path.join("p1a_fail.js"),
        "console.log('out'); console.error('TAIL_FAIL'); process.exit(1);
",
    )
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let r1 = runner
        .exec(
            "p1a-rc-1",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const tail = await h.evidence_slice({ handle: b.evidence_handle, anchor: "tail", limit: 6 });
                const head = await h.evidence_slice({ handle: b.evidence_handle, anchor: "head", offset: 0, limit: 8 });
                let bareCode = null;
                try {
                    await h.evidence_slice({ handle: b.output_ref.blake3, offset: 0, limit: 10 });
                } catch (e) {
                    bareCode = e.code;
                }
                return { ref: b.output_ref, handle: b.evidence_handle, tail, head, bareCode };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) {
                    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('alpha-你好世界-omega')"
                } else {
                    "printf '%s' 'alpha-你好世界-omega'"
                },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r1.ok, "p1a-rc-1 failed: {:?}", r1.error);
    assert!(r1.value["handle"].as_str().unwrap().starts_with("evh_"));
    assert_eq!(r1.value["tail"]["anchor"], "tail");
    assert_eq!(r1.value["tail"]["text"], "-omega");
    assert_eq!(r1.value["tail"]["has_more"], true);
    assert_eq!(r1.value["head"]["text"], "alpha-");
    assert_eq!(r1.value["head"]["slice_end"], 6);
    assert_eq!(r1.value["bareCode"], "INVALID_ARGUMENT");

    // Failed bash keeps stdout/stderr and attaches an evidence handle and hint.
    let r_fail_off =
        runner.exec("p1a-fail-off", r#"return await h.bash("node p1a_fail.js");"#, Some(10000), None, &mut gw).unwrap();
    assert!(r_fail_off.ok);
    assert_eq!(r_fail_off.value["status"], "failed");
    assert!(r_fail_off.value["evidence_handle"].as_str().unwrap().starts_with("evh_"));
    assert!(r_fail_off.value["evidence_hint"].as_str().unwrap().contains("evidence_slice"));
    assert!(r_fail_off.value.get("stdout").is_some());
    assert!(r_fail_off.value.get("stderr").is_some());

    let r_fail_with_tail = runner
        .exec(
            "p1a-fail-with-tail",
            r#"
                const b = await h.bash("node p1a_fail.js");
                const t = await h.evidence_slice({ handle: b.evidence_handle, anchor: "tail", limit: 64 });
                return { b, t, stdoutLen: b.stdout.length, stderrLen: b.stderr.length };
            "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_fail_with_tail.ok);
    assert!(r_fail_with_tail.value["b"].get("stdout").is_some());
    assert!(r_fail_with_tail.value["b"].get("stderr").is_some());
    assert!(r_fail_with_tail.value["stdoutLen"].as_u64().unwrap() > 0);
    assert!(r_fail_with_tail.value["stderrLen"].as_u64().unwrap() > 0);
    assert!(r_fail_with_tail.value["t"]["text"].as_str().unwrap().contains("TAIL_FAIL"));
    assert_eq!(r_fail_with_tail.value["t"]["streams_merged_not_interleaved"], true);
    // Big blob missing -> fail-open EVIDENCE_UNAVAILABLE
    let r_big = runner
        .exec(
            "p1a-big-missing",
            &r#"
                const b = await h.bash("__BASH_FIXTURE__", { shell: "__BASH_SHELL__" });
                return { hash: b.output_ref.blake3, handle: b.evidence_handle };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) { "[Console]::Write('Z' * 40000)" } else { "printf '%040000d' 0 | tr '0' Z" },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_big.ok);
    let blob_file = dir.path().join("data").join("blobs").join(r_big.value["hash"].as_str().unwrap());
    fs::remove_file(&blob_file).unwrap();
    let r_miss = runner
        .exec(
            "p1a-miss-check",
            &format!(
                r#"return await h.evidence_slice({{ handle: "{}", anchor: "tail", limit: 64 }});"#,
                r_big.value["handle"].as_str().unwrap()
            ),
            Some(5000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_miss.ok);
    assert_eq!(r_miss.value["available"], false);
    assert_eq!(r_miss.value["has_more"], false);
    assert_eq!(r_miss.value["error_code"], "EVIDENCE_UNAVAILABLE");
}

#[test]
fn p1b_receipt_facts_flag_off_preserves_byte_for_byte_output_and_on_projects_facts() {
    use harness_tools::{project_tool_result, project_tool_result_with_context};
    use harness_types::HarnessFeatures;

    let features_off = HarnessFeatures::default();
    assert!(!features_off.receipt_facts);

    let bash_raw = serde_json::json!({
        "job_id": "j1",
        "status": "succeeded",
        "exit_code": 0,
        "compressed": false,
        "timed_out": false,
        "cancelled": false,
        "stdout_truncated": false,
        "stderr_truncated": false,
        "stdout_lossy": false,
        "stderr_lossy": false,
        "cleanup_incomplete": false,
        "stdout": "=== 2 passed in 0.05s ===\n",
        "stderr": "",
        "output": "=== 2 passed in 0.05s ===",
        "evidence_handle": "evh_0123456789abcdef01234567"
    });

    // Default (receipt_facts = false): byte-for-byte identical to project_tool_result
    let off_proj = project_tool_result_with_context("bash", &bash_raw, &features_off, None);
    let base_proj = project_tool_result("bash", &bash_raw);
    assert_eq!(serde_json::to_string(off_proj.as_ref()).unwrap(), serde_json::to_string(base_proj.as_ref()).unwrap());
    assert!(off_proj.get("receipt_facts").is_none());

    // Enabled (receipt_facts = true): projects objective receipt_facts without altering exit/status
    let mut features_on = features_off;
    features_on.receipt_facts = true;
    let on_proj = project_tool_result_with_context("bash", &bash_raw, &features_on, None);
    assert_eq!(on_proj["status"], "succeeded");
    assert_eq!(on_proj["exit_code"], 0);
    assert_eq!(on_proj["evidence_handle"], "evh_0123456789abcdef01234567");
    let rf = on_proj.get("receipt_facts").expect("receipt_facts projected");
    assert_eq!(rf["verified_coverage"][0]["counts"]["passed"], 2);
    assert_eq!(rf["verified_coverage"][0]["is_full_suite"], false);
    assert!(rf.get("judgment").is_none());
}

#[test]
fn p1b_receipt_facts_offline_rebuild_from_real_workspace_and_tool_states() {
    use harness_tools::{
        capture_workspace_snapshot, rebuild_receipt_facts, rebuild_receipt_facts_from_tool_states, ChangeAttribution,
        FactCertainty, ReceiptRebuildInput, ReceiptToolRecord,
    };
    use serde_json::json;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("app.py"), "def f():\n    return 1\n").unwrap();

    let before = capture_workspace_snapshot(dir.path()).unwrap();
    let app_hash_v1 = before.files.get("src/app.py").unwrap().clone();

    // Simulate bash modifying src/app.py externally + creating .pytest_cache artifact
    fs::write(src_dir.join("app.py"), "def f():\n    return 2\n").unwrap();
    fs::create_dir_all(dir.path().join(".pytest_cache")).unwrap();
    fs::write(dir.path().join(".pytest_cache").join("CACHEDIR.TAG"), "Signature").unwrap();
    let after = capture_workspace_snapshot(dir.path()).unwrap();

    // Case B + Case C via rebuild_receipt_facts
    let facts = rebuild_receipt_facts(&ReceiptRebuildInput {
        records: vec![
            ReceiptToolRecord {
                tool_name: "read".to_owned(),
                args: json!({ "path": "src/app.py", "start": 1, "end": 2 }),
                result: json!({
                    "path": "src/app.py",
                    "start_line": 1,
                    "end_line": 2,
                    "blake3": app_hash_v1,
                    "rev_short": &app_hash_v1[..8]
                }),
                ..Default::default()
            },
            ReceiptToolRecord {
                tool_name: "bash".to_owned(),
                args: json!({ "command": "python fix.py" }),
                result: json!({ "status": "succeeded", "exit_code": 0, "output": "done" }),
                exit_code: Some(0),
                status: Some("succeeded".to_owned()),
                ..Default::default()
            },
        ],
        workspace_before: Some(before.clone()),
        workspace_after: Some(after.clone()),
    });
    assert!(facts.tool_accessed_ranges[0].stale);
    assert_eq!(facts.tool_accessed_ranges[0].certainty, FactCertainty::Stale);
    let chg = facts.file_changes.iter().find(|c| c.path == "src/app.py").unwrap();
    assert_eq!(chg.attribution, ChangeAttribution::UnattributedBashOrExternal);
    assert!(facts.file_changes.iter().all(|c| !c.path.contains(".pytest_cache")));

    // Offline rebuild from tool.state event list
    let events = vec![
        json!({
            "state": "completed",
            "name": "read",
            "meta": { "path": "src/app.py", "start_line": 1, "end_line": 2, "blake3": app_hash_v1 },
            "output": serde_json::to_string(&json!({ "path": "src/app.py", "start_line": 1, "end_line": 2, "blake3": app_hash_v1 })).unwrap(),
            "output_truncated": false
        }),
        json!({
            "state": "completed",
            "name": "bash",
            "meta": { "command": "pytest -k test_f" },
            "output": serde_json::to_string(&json!({ "status": "succeeded", "exit_code": 0, "output": "=== 1 passed in 0.01s ===" })).unwrap(),
            "output_truncated": false
        }),
    ];
    let from_events = rebuild_receipt_facts_from_tool_states(&events, Some(&before), Some(&after));
    assert_eq!(from_events.tool_accessed_ranges.len(), 1);
    assert!(from_events.tool_accessed_ranges[0].stale);
    assert_eq!(from_events.verified_coverage.len(), 1);
    assert_eq!(from_events.verified_coverage[0].counts.unwrap().passed, 1);
    assert!(from_events.verified_coverage[0].env_conditions.is_scoped_check);
}

#[test]
fn b1_logs_truncated_reports_counts_and_model_hint_while_untruncated_is_byte_identical() {
    let (_dir, _root, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // 1. 500 logs followed by extra log + console.error
    let r_lines = runner
        .exec(
            "b1-e2e-lines",
            r#"
                for (let i = 0; i < 500; i++) console.log("L" + i);
                console.log("DROPPED_LOG");
                console.error("TAIL_ERROR");
                return "ok";
            "#,
            Some(5000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_lines.ok, "b1-e2e-lines failed: {:?}", r_lines.error);
    assert_eq!(r_lines.logs.len(), 500);
    assert_eq!(r_lines.logs_truncated, Some(true));
    assert_eq!(r_lines.dropped_log_calls, Some(2));
    assert_eq!(r_lines.dropped_error_calls, Some(1));

    let model_logs_lines = harness_tools::project_run_code_logs_for_model(
        &r_lines.logs,
        r_lines.logs_truncated,
        r_lines.dropped_log_calls,
        r_lines.dropped_error_calls,
        false,
    );
    assert_eq!(model_logs_lines.len(), 501);
    assert_eq!(
        model_logs_lines.last().unwrap(),
        "[logs truncated: 2 console calls dropped, including 1 console.error]"
    );
    let model_json_lines = serde_json::to_string(&serde_json::json!({
        "ok": r_lines.ok,
        "value": r_lines.value,
        "logs": model_logs_lines.as_ref(),
    }))
    .unwrap();
    assert!(model_json_lines.contains("[logs truncated: 2 console calls dropped, including 1 console.error]"));

    // 2. Single oversized log (> 256 KiB) followed by console.error
    let r_chars = runner
        .exec(
            "b1-e2e-chars",
            r#"
                console.log("x".repeat(256 * 1024 + 1));
                console.error("TAIL_ERROR");
                return "ok";
            "#,
            Some(5000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_chars.ok, "b1-e2e-chars failed: {:?}", r_chars.error);
    assert_eq!(r_chars.logs.len(), 1);
    assert_eq!(r_chars.logs_truncated, Some(true));
    assert_eq!(r_chars.dropped_log_calls, Some(1));
    assert_eq!(r_chars.dropped_error_calls, Some(1));

    let model_logs_chars = harness_tools::project_run_code_logs_for_model(
        &r_chars.logs,
        r_chars.logs_truncated,
        r_chars.dropped_log_calls,
        r_chars.dropped_error_calls,
        false,
    );
    assert_eq!(
        model_logs_chars.last().unwrap(),
        "[logs truncated: 1 console calls dropped, including 1 console.error]"
    );

    // 3. Untruncated control: fields are None and model output is byte-for-byte identical
    let r_clean = runner
        .exec(
            "b1-e2e-clean",
            r#"
                console.log("hello");
                console.error("err");
                return 42;
            "#,
            Some(5000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_clean.ok);
    assert_eq!(r_clean.logs_truncated, None);
    assert_eq!(r_clean.dropped_log_calls, None);
    assert_eq!(r_clean.dropped_error_calls, None);

    let model_logs_clean = harness_tools::project_run_code_logs_for_model(
        &r_clean.logs,
        r_clean.logs_truncated,
        r_clean.dropped_log_calls,
        r_clean.dropped_error_calls,
        false,
    );
    assert!(matches!(model_logs_clean, std::borrow::Cow::Borrowed(_)));
    let raw_json = serde_json::to_string(&serde_json::json!({
        "ok": r_clean.ok,
        "value": r_clean.value,
        "logs": &r_clean.logs,
    }))
    .unwrap();
    let model_json = serde_json::to_string(&serde_json::json!({
        "ok": r_clean.ok,
        "value": r_clean.value,
        "logs": model_logs_clean.as_ref(),
    }))
    .unwrap();
    assert_eq!(model_json, raw_json);

    // 4. Backward compatibility: legacy JSON without truncation fields deserializes as None
    let legacy: harness_tools::RunCodeExecOutcome = serde_json::from_value(serde_json::json!({
        "ok": true,
        "value": 1,
        "logs": ["a"],
        "duration_ms": 1,
        "wall_ms": 2,
        "revoked_late_timers": 0,
        "reused_warm_process": false,
        "runner_pid": 123
    }))
    .unwrap();
    assert_eq!(legacy.logs_truncated, None);
    assert_eq!(legacy.dropped_log_calls, None);
    assert_eq!(legacy.dropped_error_calls, None);
}

#[test]
#[cfg(unix)]
fn short_shell_reports_real_pipeline_status_without_changing_defaults() {
    let (_dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let script = r#"
        const verified = await h.sh('(printf "out"; printf "err" >&2; exit 7) | cat', {pipefail:true});
        const implicit = await h.sh('false | cat');
        const early = await h.bash('yes | head -n1');
        const warning = await h.sh('echo "FAILED tests: 0"', {pipefail:true});
        let unsupported;
        try { await h.sh('true', {shell:'sh', pipefail:true}); } catch (e) { unsupported = e.code; }
        return {verified, implicit, early:early.status, warning, unsupported};
    "#;
    let out = runner.exec("shell-status", script, Some(8000), None, &mut gw).unwrap();
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.value["verified"]["status"], "failed");
    assert_eq!(out.value["verified"]["exit_code"], 7);
    assert_eq!(out.value["verified"]["stdout"], "out");
    assert_eq!(out.value["verified"]["stderr"], "err");
    assert!(out.value["verified"].get("output").is_none());
    assert_eq!(out.value["implicit"]["status"], "succeeded");
    assert_eq!(out.value["early"], "succeeded");
    assert_eq!(out.value["warning"]["status"], "succeeded");
    assert_eq!(out.value["unsupported"], "INVALID_ARGUMENT");
}

#[test]
fn targeted_verify_keeps_write_exclusion_but_allows_concurrent_gateway_reads() {
    let (_dir, root, mut gw) = new_gateway_harness();
    let mut features = gw.features().clone();
    features.targeted_verify = true;
    gw.set_features(features);
    fs::write(
        root.join("fixture.cjs"),
        r#"
        const fs = require("node:fs");
        fs.writeFileSync("ready.txt","ready");
        const t = setInterval(() => {
            if (fs.existsSync("release.txt")) {
                clearInterval(t);
                console.log("========== 1 passed in 0.10s ==========");
            }
        }, 10);
    "#,
    )
    .unwrap();
    let bin = if cfg!(windows) {
        fs::write(root.join("check.cmd"), "@echo off\r\nnode fixture.cjs\r\n").unwrap();
        ".\\check.cmd"
    } else {
        #[cfg(unix)]
        write_executable_script(&root.join("check"), "#!/bin/sh\nexec node fixture.cjs\n");
        "./check"
    };
    gw.set_pytest_bin(Some(bin.into()));
    let write_lock = gw.write_lock();
    let gateway = Arc::new(Mutex::new(gw));
    let shared = Arc::clone(&gateway);
    let job = thread::spawn(move || {
        ToolGateway::verify_targets_shared(
            &shared,
            &serde_json::json!({"targets":["test_fixture.py::test_ok"],"timeout_ms":10000}),
            None,
        )
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !root.join("ready.txt").is_file() && !job.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let in_progress = root.join("ready.txt").is_file();
    let exclusive = write_lock.try_lock().is_err();
    let read =
        gateway.try_lock().ok().map(|mut gw| gw.call_tool("read", serde_json::json!({"path":"ready.txt"})).is_ok());
    fs::write(root.join("release.txt"), "ok").unwrap();
    let result = job.join().unwrap().unwrap();
    assert!(in_progress && exclusive);
    assert_eq!(read, Some(true));
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(gateway.lock().unwrap().last_verify_result().unwrap().exit_code, Some(0));
    assert!(write_lock.try_lock().is_ok());
}

#[test]
fn read_many_returns_canonical_reads_in_order_and_never_writes() {
    let (_dir, root, mut gateway) = new_gateway_harness();
    let a = "a\r\n中文\r\nend";
    let b = "pub fn answer() {}\n";
    fs::write(root.join("a"), a).unwrap();
    fs::write(root.join("b.rs"), b).unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gateway.begin_batch(BatchOptions::default()).unwrap();
    let ordinary = runner.exec("serial", r#"
        const rows = await Promise.all([h.read('b.rs',{outline_only:true}), h.read('a',{start:2,end:2}), h.read('b.rs')]);
        return {rows,raw:rows[1].content};
    "#, None, None, &mut gateway).unwrap();
    let many = runner
        .exec(
            "many",
            r#"
        const rows = await h.read_many([{path:'b.rs',outline_only:true}, {path:'a',start:2,end:2}, 'b.rs']);
        return {rows,raw:rows[1].content};
    "#,
            None,
            None,
            &mut gateway,
        )
        .unwrap();
    assert!(ordinary.ok && many.ok, "{ordinary:?} {many:?}");
    assert_eq!(many.value, ordinary.value);
    assert_eq!(many.value["raw"], "中文\r\n");
    assert_eq!(many.value["rows"][1]["numbered_content"], "2: 中文");
    assert!(many.value["rows"][1].get("content").is_none());

    let bad = runner
        .exec(
            "bad",
            r#"
        await h.read_many(['a',{path:'b.rs',content:'not a write'}]);
        await h.write('never-created','not reached');
    "#,
            None,
            None,
            &mut gateway,
        )
        .unwrap();
    assert!(!bad.ok);
    assert_eq!(bad.error.unwrap().code, "INVALID_ARGUMENT");
    assert!(!root.join("never-created").exists());

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let err = RunCodeHost::call_tool(
        &mut gateway,
        "h.read_many",
        serde_json::json!({"reads":[{"path":"a"},{"path":"b.rs"}]}),
        Some(cancelled),
    )
    .unwrap_err();
    assert!(matches!(err, ToolsError::Cancelled(_)));
    assert_eq!(fs::read_to_string(root.join("a")).unwrap(), a);
    assert_eq!(fs::read_to_string(root.join("b.rs")).unwrap(), b);
    assert!(gateway.commit_batch().unwrap().changes.is_empty());
}

#[test]
#[ignore = "offline warm-runner comparison; not a latency gate"]
fn read_many_compare_native_file_elapsed() {
    let (_dir, root, mut gateway) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let files = (0..6).map(|i| format!("source-{i}.txt")).collect::<Vec<_>>();
    for name in &files {
        fs::write(root.join(name), format!("{name}\n{}", format!("{}\n", "x".repeat(100)).repeat(5000))).unwrap();
    }
    let prefix = format!("const files = {}; ", serde_json::to_string(&files).unwrap());
    let scripts = [
        "const rows = await Promise.all(files.map(p=>h.read(p,{start:1,end:3})));",
        "const rows = await h.read_many(files.map(path=>({path,start:1,end:3})));",
    ]
    .map(|script| format!("{prefix}{script} return rows.map(r=>[r.blake3,r.content]);"));
    let mut samples = [Vec::new(), Vec::new()];
    let mut expected = None;
    for round in 0..12 {
        for index in [round % 2, 1 - round % 2] {
            let start = std::time::Instant::now();
            let r =
                runner.exec(&format!("compare-{round}-{index}"), &scripts[index], None, None, &mut gateway).unwrap();
            let micros = start.elapsed().as_micros();
            assert!(r.ok, "{r:?}");
            assert_eq!(expected.get_or_insert_with(|| r.value.clone()), &r.value);
            if round != 0 {
                samples[index].push(micros);
            }
        }
    }
    for v in &mut samples {
        v.sort_unstable();
    }
    eprintln!(
        "warm file fixture median: Promise.all={} us read_many={} us; n={} each",
        samples[0][5],
        samples[1][5],
        samples[0].len()
    );
}

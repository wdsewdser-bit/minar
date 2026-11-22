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
            r#"
                const b = await h.bash(
                    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('alpha-你好世界-omega')",
                    { shell: "power_shell" }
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
            "#,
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
            BashOptions {
                shell: BashShell::Cmd,
                max_capture_bytes: Some(24),
                ..BashOptions::default()
            },
        )
        .unwrap();
    assert!(trunc_bash.stdout_truncated);
    let trunc_ref = trunc_bash.output_ref.unwrap();
    let r_trunc = runner
        .exec(
            "ev-slice-trunc",
            &format!(
                r#"return await h.evidence_slice({{ ref: "{}", offset: 0, limit: 64 }});"#,
                trunc_ref.blake3
            ),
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
        r_cross.value["crossErr"],
        r_cross.value["missingErr"],
        "cross-session rejection must not leak whether the blob exists"
    );

    // 4. Limit > 8192 clipped to 8192 (clipped: true) and disk blob corruption / deletion error
    let r_big = runner
        .exec(
            "ev-slice-big",
            r#"
                const b = await h.bash(
                    "[Console]::Write('X' * 40000)",
                    { shell: "power_shell" }
                );
                const s = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 16384 });
                return { ref: b.output_ref, slice: s };
            "#,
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
    assert!(r_corrupt.value["message"]
        .as_str()
        .unwrap()
        .contains("EVIDENCE_BLOB_CORRUPTED"));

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
    assert!(r_deleted.value["message"]
        .as_str()
        .unwrap()
        .contains("EVIDENCE_BLOB_MISSING"));
}

#[test]
fn p1b_pytest_summary_in_run_code_and_evidence_slice_roundtrip() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // Write a helper script in workspace that outputs realistic pytest logs for each case and exits with the right code
    let gen_script = r#"
const mode = process.argv[2];
if (mode === "v_pass") {
  console.log("============================= test session starts =============================");
  console.log("platform win32 -- Python 3.12.2, pytest-8.3.2");
  console.log("rootdir: D:\\repo");
  console.log("collected 2 items\n");
  console.log("tests\\test_ok.py::test_a PASSED                                         [ 50%]");
  console.log("tests\\test_ok.py::test_b SKIPPED (reason)                               [100%]\n");
  console.log("======================== 1 passed, 1 skipped in 0.03s =========================");
  process.exit(0);
} else if (mode === "q_fail") {
  console.log(".F                                                                       [100%]");
  console.log("================================== FAILURES ===================================");
  console.log("_________________________________ test_broken _________________________________");
  console.log("    def test_broken():");
  console.log(">       assert 1 == 2, 'mismatch in test_broken'");
  console.log("E       AssertionError: mismatch in test_broken");
  console.log("E       assert 1 == 2");
  console.log("tests\\sub\\test_mod.py:27: AssertionError");
  console.log("=========================== short test summary info ===========================");
  console.log("FAILED tests\\sub\\test_mod.py::test_broken - AssertionError: mismatch in test_broken");
  console.log("1 failed, 1 passed in 0.05s");
  process.exit(1);
} else if (mode === "collect_err") {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 0 items / 1 error\n");
  console.log("=================================== ERRORS ====================================");
  console.log("___________________ ERROR collecting tests\\bad\\test_syntax.py _________________");
  console.log("tests\\bad\\test_syntax.py:9: in <module>");
  console.log("    import missing_pkg");
  console.log("E   ModuleNotFoundError: No module named 'missing_pkg'");
  console.log("=========================== short test summary info ===========================");
  console.log("ERROR tests\\bad\\test_syntax.py");
  console.log("============================== 1 error in 0.04s ===============================");
  process.exit(2);
} else if (mode === "truncated") {
  console.log("============================= test session starts =============================");
  console.log("rootdir: D:\\repo");
  console.log("collected 4 items\n");
  console.log("tests\\test_trunc.py::test_1 PASSED                                      [ 25%]");
  console.log("tests\\test_trunc.py::test_2 FAILED                                      [ 50%]");
  console.log("================================== FAILURES ===================================");
  console.log("___________________________________ test_2 ____________________________________");
  console.log(">       assert False");
  console.log("E       AssertionError");
  console.log("tests\\test_trunc.py:14: AssertionError");
  process.exit(1);
} else {
  console.log("plain non-pytest command output line 1\nline 2");
  process.exit(1);
}
"#;
    fs::write(ws.join("emit_pytest.js"), gen_script).unwrap();

    // 1. With pytest_summary = false (default): no summary fields are injected
    let off_res = runner
        .exec(
            "p1b-off",
            r#"return await h.bash("node emit_pytest.js q_fail");"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(off_res.ok);
    assert!(off_res.value.get("parsed_ok").is_none());
    assert!(off_res.value.get("summary").is_none());
    assert_eq!(off_res.value["status"], "failed");
    assert_eq!(off_res.value["exit_code"], 1);

    // 2. Enable pytest_summary = true and verify all 6 scenarios + evidence_slice recovery
    let mut feat = gw.features().clone();
    feat.pytest_summary = true;
    gw.set_features(feat);

    let on_res = runner
        .exec(
            "p1b-on",
            r#"
                const vPass = await h.bash("node emit_pytest.js v_pass");
                const qFail = await h.bash("node emit_pytest.js q_fail");
                const collErr = await h.bash("node emit_pytest.js collect_err");
                const trunc = await h.bash("node emit_pytest.js truncated");
                const unparsed = await h.bash("node emit_pytest.js unparsed");
                const slice = await h.evidence_slice({ ref: qFail.evidence_ref, offset: 0, limit: 8192 });
                return { vPass, qFail, collErr, trunc, unparsed, sliceText: slice.text };
            "#,
            Some(25000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(on_res.ok, "p1b-on failed: {:?}", on_res.error);
    let v = &on_res.value;

    // v_pass
    assert_eq!(v["vPass"]["status"], "succeeded");
    assert_eq!(v["vPass"]["exit_code"], 0);
    assert_eq!(v["vPass"]["parsed_ok"], true);
    assert_eq!(v["vPass"]["summary"]["passed"], 1);
    assert_eq!(v["vPass"]["summary"]["skipped"], 1);
    assert_eq!(v["vPass"]["summary"]["failed"], 0);

    // q_fail + evidence_slice recovery
    assert_eq!(v["qFail"]["status"], "failed");
    assert_eq!(v["qFail"]["exit_code"], 1);
    assert_eq!(v["qFail"]["parsed_ok"], true);
    assert_eq!(v["qFail"]["summary"]["passed"], 1);
    assert_eq!(v["qFail"]["summary"]["failed"], 1);
    assert_eq!(
        v["qFail"]["summary"]["failed_tests"],
        serde_json::json!(["tests/sub/test_mod.py::test_broken"])
    );
    assert!(v["qFail"]["raw_chars"].as_u64().unwrap() > 0);
    assert!(v["qFail"]["summary_chars"].as_u64().unwrap() > 0);
    assert!(v["sliceText"]
        .as_str()
        .unwrap()
        .contains("_______________________________ test_broken _______________________________"));

    // collect_err
    assert_eq!(v["collErr"]["status"], "failed");
    assert_eq!(v["collErr"]["exit_code"], 2);
    assert_eq!(v["collErr"]["parsed_ok"], true);
    assert_eq!(v["collErr"]["summary"]["errors"], 1);
    assert_eq!(
        v["collErr"]["summary"]["failed_tests"],
        serde_json::json!(["tests/bad/test_syntax.py"])
    );

    // truncated
    assert_eq!(v["trunc"]["parsed_ok"], true);
    assert_eq!(v["trunc"]["summary"]["truncated"], true);
    assert_eq!(
        v["trunc"]["summary"]["failed_tests"],
        serde_json::json!(["tests/test_trunc.py::test_2"])
    );

    // unparsed -> fail-open
    assert_eq!(v["unparsed"]["parsed_ok"], false);
    assert_eq!(v["unparsed"]["status"], "failed");
    assert_eq!(v["unparsed"]["exit_code"], 1);
    assert!(v["unparsed"]["output"]
        .as_str()
        .unwrap()
        .contains("plain non-pytest command output line 1"));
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
        fs::write(ws.join("pytest.cmd"), "@echo off
node mock_pytest.js %*
").unwrap();
    } else {
        let sh_path = ws.join("pytest");
        fs::write(&sh_path, "#!/bin/sh\nexec node mock_pytest.js \"$@\"\n").unwrap();
    }

    // 1. Feature flag off (default): tool not in schema, h.verify_targets rejected, h.bash untouched
    let off_classic = HarnessFeatures::vanilla_classic();
    assert!(!off_classic.targeted_verify);
    let schema_off = tool_surface_for_features(&off_classic);
    assert!(!schema_off["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "verify_targets"));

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
    assert!(off_call.value["msg"]
        .as_str()
        .unwrap()
        .contains("CAPABILITY_UNSUPPORTED"));

    // 2. Enable targeted_verify: schema includes verify_targets in ClassicTools
    let mut on_classic = off_classic.clone();
    on_classic.targeted_verify = true;
    let schema_on = tool_surface_for_features(&on_classic);
    assert!(schema_on["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "verify_targets"));

    let mut feat = gw.features().clone();
    feat.targeted_verify = true;
    gw.set_features(feat);

    let bin = if cfg!(windows) { ".\\\\pytest.cmd" } else { "./pytest" };

    // 3. All passed + unknown baseline + evidence_slice + scope="targeted"
    let pass_res = runner
        .exec(
            "p3-pass",
            &format!(r#"
                const res = await h.verify_targets({{
                    targets: ["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"],
                    pytest_bin: "{bin}"
                }});
                const slice = await h.evidence_slice({{ ref: res.evidence_ref, offset: 0, limit: 8192 }});
                return {{ res, sliceText: slice.text }};
            "#),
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
    assert_eq!(
        pr["passed_targets"],
        serde_json::json!(["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"])
    );
    assert_eq!(pr["failed_targets"], serde_json::json!([]));
    assert!(pass_res.value["sliceText"]
        .as_str()
        .unwrap()
        .contains("2 passed in 0.02s"));

    // 4. New failure + baseline still_red preserved (session baseline recorded on gateway)
    gw.set_baseline_failures(Some(vec![
        "tests\\test_suite.py::test_old_fail".to_owned(),
        "tests\\test_suite.py::test_unrun_base".to_owned(),
    ]));
    let new_fail_res = runner
        .exec(
            "p3-new-fail",
            &format!(r#"return await h.verify_targets({{
                targets: ["tests/test_suite.py::test_ok", "tests/test_suite.py::test_old_fail", "tests/test_suite.py::test_new_fail"],
                pytest_bin: "{bin}"
            }});"#),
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
    assert_eq!(
        nf["new_failures"],
        serde_json::json!(["tests/test_suite.py::test_new_fail"])
    );
    assert_eq!(
        nf["baseline_changes"]["still_red"],
        serde_json::json!(["tests/test_suite.py::test_old_fail"])
    );
    assert_eq!(
        nf["baseline_changes"]["not_run"],
        serde_json::json!(["tests/test_suite.py::test_unrun_base"])
    );
    assert_eq!(nf["baseline_changes"]["turned_green"], serde_json::json!([]));

    // 5. Baseline failure turned green
    let green_res = runner
        .exec(
            "p3-green",
            &format!(r#"return await h.verify_targets({{
                targets: ["tests/test_suite.py::test_ok", "tests/test_suite.py::test_turned_green"],
                baseline_failures: ["tests/test_suite.py::test_turned_green"],
                pytest_bin: "{bin}"
            }});"#),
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
    assert_eq!(
        gr["baseline_changes"]["turned_green"],
        serde_json::json!(["tests/test_suite.py::test_turned_green"])
    );

    // 6. Selector no match -> status="no_match" (never marked "passed")
    let nomatch_res = runner
        .exec(
            "p3-nomatch",
            &format!(r#"return await h.verify_targets({{ targets: ["tests/test_nomatch.py::test_missing"], pytest_bin: "{bin}" }});"#),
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
            &format!(r#"return await h.verify_targets({{ targets: ["tests/test_sleep.py::test_slow"], timeout_ms: 150, pytest_bin: "{bin}" }});"#),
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


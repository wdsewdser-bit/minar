//! What a script may do, and what of its value and its logs reaches the model.

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use harness_tools::{RunCodeConfig, RunCodeRunner};
use serde_json::Value;

use super::support::{new_gateway_harness, RecordingHost};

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

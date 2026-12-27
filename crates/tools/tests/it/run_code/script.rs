//! What a script gets from the tools, and what of its value and its logs reaches the model. What needs no gateway is
//! tested with the runner itself (runners/run-code/test).

use std::fs;
use std::path::Path;
use std::process::Command;

use harness_tools::{project_run_code_logs_for_model, project_tool_result};
use serde_json::{json, Value};

use super::support::Scripts;

#[test]
fn a_script_sees_the_whole_of_a_result_that_it_returns_in_short() {
    let sample = "first\r\n\r\n  中文: value\nlast\n";
    let mut scripts = Scripts::new();
    scripts.write("a.txt", sample);
    scripts.write(
        "out.cjs",
        "console.log('build complete'); console.error('lint notice'); process.exitCode = Number(process.argv[2]);",
    );
    let outcome = scripts.run(
        "const read = await h.read('a.txt');
        const bash = await h.bash('node out.cjs 0');
        console.log(read);
        console.log({ nested: bash });
        console.log(bash.stdout);
        return { seen: [read.content, bash.stdout.trim(), bash.stderr.trim()], read, nested: [{ bash }],
            failed: await h.bash('node out.cjs 2') };",
    );
    assert!(outcome.ok, "{:?}", outcome.error);
    let (value, logs) = (&outcome.value, &outcome.logs);
    assert_eq!(value["seen"], json!([sample, "build complete", "lint notice"]));
    let read = &value["read"];
    assert!(read["numbered_content"].is_string() && read.get("content").is_none(), "{read}");
    let rev = read["rev_short"].as_str().unwrap();
    assert_eq!(logs[0], format!("a.txt 1-4/4 rev {rev}\n1: first\n2: \n3:   中文: value\n4: last"));
    let logged: Value = serde_json::from_str(&logs[1]).unwrap();
    for bash in [&value["nested"][0]["bash"], &logged["nested"]] {
        assert!(bash["output"].is_string() && bash.get("stdout").is_none() && bash.get("stderr").is_none(), "{bash}");
    }
    assert_eq!(logs[2].trim(), "build complete");
    let failed = &value["failed"];
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["stdout"].as_str().unwrap().trim(), "build complete");
    assert_eq!(failed["stderr"].as_str().unwrap().trim(), "lint notice");
}

#[test]
fn rust_and_node_shorten_a_result_in_the_same_way() {
    let read = |start: usize, end: usize, content: &str, numbered: &str| {
        json!({"tool": "h.read", "value": {"path": "a.rs", "start_line": start, "end_line": end, "total_lines": 8,
            "content": content, "rev_short": "12345678", "numbered_content": numbered}})
    };
    let bash = |changes: Value| {
        let mut result = json!({"job_id": "j1", "status": "succeeded", "exit_code": 0, "compressed": false,
            "timed_out": false, "cancelled": false, "stdout_truncated": false, "stderr_truncated": false,
            "stdout_lossy": false, "stderr_lossy": false, "cleanup_incomplete": false,
            "stdout": "build complete\r\n", "stderr": "lint notice\n", "output": "build complete\nlint notice",
            "output_ref": {"blake3": "0f", "rev_short": "0f", "bytes": 26, "media_type": "text/plain; charset=utf-8"}});
        for (name, value) in changes.as_object().unwrap() {
            result[name] = value.clone();
        }
        json!({ "tool": "h.bash", "value": result })
    };
    let results = [
        read(3, 6, "first\r\n\r\n  中文: value\nlast", "3: first\n4: \n5:   中文: value\n6: last"),
        read(1, 1, "last\r", "1: last"),
        read(1, 1, "", "1: fn a()"),
        bash(json!({"warnings": ["w1"], "output": "build complete\nlint notice\n[warning: w1]"})),
        bash(json!({"status": "failed", "exit_code": 1, "output": "err"})),
        bash(json!({"stdout_truncated": true})),
        bash(json!({"stdout": "", "output": "lint notice"})),
        json!({"tool": "h.read", "value": null}),
        json!({"tool": "h.bash", "value": [1, 2, 3]}),
    ];
    let shorten = |result: &Value| project_tool_result(result["tool"].as_str().unwrap(), &result["value"]).into_owned();
    let in_rust: Vec<_> = results.iter().map(shorten).collect();

    let script = "import { pathToFileURL } from 'node:url';
        const { projectToolResult } = await import(pathToFileURL(process.argv[1]).href);
        const results = JSON.parse(process.argv[2]);
        console.log(JSON.stringify(results.map(({ tool, value }) => projectToolResult(tool, value))));";
    let module = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runners/run-code/model_view.mjs");
    let node = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .arg(module)
        .arg(json!(results).to_string())
        .output()
        .unwrap();
    assert!(node.status.success(), "{}", String::from_utf8_lossy(&node.stderr));
    let in_node: Vec<Value> = serde_json::from_slice(&node.stdout).unwrap();
    assert_eq!(in_node, in_rust);
}

#[test]
fn dropped_lines_of_a_log_are_counted_for_the_model() {
    let mut scripts = Scripts::new();
    let cut = scripts.run("for (let i = 0; i <= 500; i++) console.log(i); console.error('last'); return 'ok';");
    let counts = (cut.logs_truncated, cut.dropped_log_calls, cut.dropped_error_calls);
    assert_eq!((cut.logs.len(), counts), (500, (Some(true), Some(2), Some(1))));
    let shown = project_run_code_logs_for_model(&cut.logs, counts.0, counts.1, counts.2, false);
    assert_eq!(shown.len(), 501);
    assert_eq!(shown[500], "[logs truncated: 2 console calls dropped, including 1 console.error]");

    let whole = scripts.run("console.log('hello'); console.error('err'); return 42;");
    let counts = (whole.logs_truncated, whole.dropped_log_calls, whole.dropped_error_calls);
    assert_eq!(counts, (None, None, None));
    assert_eq!(project_run_code_logs_for_model(&whole.logs, None, None, None, false), whole.logs);
}

#[test]
fn code_left_waiting_when_a_script_returns_is_reported_to_the_model() {
    let mut scripts = Scripts::new();
    scripts.write("a.txt", "original");
    let outcome = scripts.run(
        "['a.txt'].forEach(async (f) => { await h.read(f); await h.write(f, 'changed', { force: true }); });
        return 'done';",
    );
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(fs::read_to_string(scripts.workspace.join("a.txt")).unwrap(), "original");
    let [warning] = &outcome.logs[..] else { panic!("{:?}", outcome.logs) };
    assert!(warning.starts_with("[warning] 1 h.* call(s) were still running"), "{warning}");
}

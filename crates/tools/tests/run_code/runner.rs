//! The process behind run_code: its start, its reuse, its end and its death.

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use harness_tools::{is_process_alive, CancelToken, RunCodeConfig, RunCodeRunner, ToolsError};
use serde_json::Value;

use super::support::{new_gateway_harness, runner_after};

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
fn cancelling_ends_the_wait_for_a_runner_that_does_not_start() {
    let (dir, _ws, mut gw) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(runner_after(&dir, "await new Promise(() => setInterval(() => {}, 1000));"));
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    let user = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        stop.cancel();
    });
    let started = std::time::Instant::now();
    let error = runner.exec("no-start", "return 1", Some(30_000), Some(cancel), &mut gw).unwrap_err();
    user.join().unwrap();
    assert!(matches!(error, ToolsError::Cancelled(_)), "{error}");
    // Without the cancel it waits for the whole start limit of a minute.
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
}

#[test]
fn a_runner_that_dies_in_the_middle_of_a_program_says_why() {
    let (dir, _ws, mut gw) = new_gateway_harness();
    let script = dir.path().join("runner.mjs");
    fs::write(
        &script,
        r#"
        import { writeSync } from "node:fs";
        import readline from "node:readline";
        console.log(JSON.stringify({ type: "ready" }));
        readline.createInterface({ input: process.stdin }).on("line", () => {
            writeSync(2, "last GCs\nFATAL ERROR: heap out of memory\n");
            process.exit(134);
        });
    "#,
    )
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig { runner_script: Some(script), ..RunCodeConfig::default() });
    let error = runner.exec("crash", "return 1;", Some(20_000), None, &mut gw).unwrap_err().to_string();
    let reason = "run_code runner exited unexpectedly: last GCs | FATAL ERROR: heap out of memory";
    assert_eq!(error, format!("RUNNER_CRASHED: {reason}"));
    assert!(!runner.is_running());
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

    // Warm exec samples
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
    eprintln!("warm exec avg={avg_ms:.2}ms, samples={exec_wall_ms:?}");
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
fn a_crashed_runner_is_started_again() {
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

    let res = runner.exec("after-crash", "return 6 * 7;", None, None, &mut gw).unwrap();
    assert_eq!((res.ok, &res.value), (true, &serde_json::json!(42)));
    assert_ne!(res.runner_pid, pid1);
    assert_eq!(runner.spawn_count(), 2);
}

//! The process behind run_code: its start, its reuse, its end and its death.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use harness_tools::jobs::JobOutputTail;
use harness_tools::{is_process_alive, CancelToken, RunCodeConfig, RunCodeHost, RunCodeRunner, ToolsError};
use serde_json::Value;

use super::support::{new_gateway_harness, runner_after, Scripts};

/// A host with the same answer for every call of a program.
struct Host<F>(F);

impl<F: FnMut() -> Value + Send> RunCodeHost for Host<F> {
    fn call_tool(&mut self, _: &str, _: Value, _: Option<CancelToken>) -> Result<Value, ToolsError> {
        Ok((self.0)())
    }
}

#[track_caller]
fn ends(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while is_process_alive(pid) {
        assert!(Instant::now() < deadline, "the runner {pid} is still there");
        thread::sleep(Duration::from_millis(20));
    }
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
fn a_runner_that_cannot_start_says_why() {
    let (dir, _ws, mut gw) = new_gateway_harness();
    let mut start = |config| RunCodeRunner::new(config).exec("no-start", "return 1", None, None, &mut gw).unwrap_err();
    let broken = runner_after(&dir, "console.error('out of handles'); process.exit(1);");
    let why = "STARTUP_FAILED: node run_code runner exited before ready: out of handles";
    assert_eq!(start(broken).to_string(), why);
    let missing = RunCodeConfig { runner_script: Some(dir.path().join("missing.mjs")), ..RunCodeConfig::default() };
    assert!(matches!(start(missing), ToolsError::NotFound { path } if path.ends_with("missing.mjs")));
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
    let started = Instant::now();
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
        setInterval(() => {}, 1000);
    "#,
    )
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig { runner_script: Some(script), ..RunCodeConfig::default() });
    let pid = runner.warm_up().unwrap();
    let started = Instant::now();
    let err = runner.exec("bad-line", "return 1;", Some(20_000), None, &mut gw).unwrap_err();
    assert!(err.to_string().contains("not valid JSON"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    ends(pid);
}

#[test]
fn a_call_sees_what_the_program_has_printed_and_can_end_it() {
    let printed = JobOutputTail::default();
    let cancel = CancelToken::new().with_job_output(printed.clone(), None);
    let mut seen = None;
    let mut host = Host(|| {
        seen = printed.summary();
        cancel.cancel();
        Value::Null
    });
    let code = "console.log('one'); console.log('two'); await h.bash('make');";
    let error = RunCodeRunner::new(RunCodeConfig::default())
        .exec("printed", code, None, Some(cancel.clone()), &mut host)
        .unwrap_err();
    assert!(matches!(error, ToolsError::Cancelled(_)), "{error}");
    assert_eq!(seen.as_deref(), Some("one\ntwo\n"));
}

#[test]
fn a_runner_starts_with_the_first_program_and_serves_the_next_ones() {
    let mut scripts = Scripts::new();
    assert_eq!((scripts.runner.spawn_count(), scripts.runner.runner_pid()), (0, None));
    let first = scripts.run("return 2 + 3;");
    assert_eq!((&first.value, first.reused_warm_process), (&Value::from(5), false));
    let next = scripts.run("return 10;");
    assert_eq!((&next.value, next.reused_warm_process), (&Value::from(10), true));
    assert_eq!((next.runner_pid, scripts.runner.spawn_count()), (first.runner_pid, 1));
}

#[test]
fn cancelling_a_program_ends_its_process_and_the_next_one_gets_another() {
    let Scripts { dir: _dir, mut runner, mut gateway, .. } = Scripts::new();
    let old_pid = runner.warm_up().unwrap();
    let cancel = CancelToken::new();
    let cancelling = thread::spawn({
        let cancel = cancel.clone();
        move || {
            thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        }
    });
    let error = runner.exec("cancelled", "await new Promise(() => {});", None, Some(cancel), &mut gateway).unwrap_err();
    assert!(matches!(error, ToolsError::Cancelled(_)), "{error:?}");
    cancelling.join().unwrap();
    ends(old_pid);
    let next = runner.exec("next", "return 'recovered';", None, None, &mut gateway).unwrap();
    assert_eq!((&next.value, runner.spawn_count()), (&Value::from("recovered"), 2));
}

#[test]
fn a_crashed_runner_is_started_again() {
    let mut scripts = Scripts::new();
    let pid = scripts.runner.warm_up().unwrap();
    let _ = harness_tools::terminate_process_tree_toolhelp(pid, 1, Instant::now() + Duration::from_secs(30));
    thread::sleep(Duration::from_millis(80));
    let next = scripts.run("return 6 * 7;");
    assert_eq!((&next.value, scripts.runner.spawn_count()), (&Value::from(42), 2));
}

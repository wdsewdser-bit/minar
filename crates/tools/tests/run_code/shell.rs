//! Commands that a script starts.

use std::fs;
use std::thread;
use std::time::Duration;

use harness_tools::{is_process_alive, RunCodeConfig, RunCodeRunner, ToolsError};

use super::support::new_gateway_harness;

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

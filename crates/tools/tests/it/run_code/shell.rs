//! Commands that a script starts.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use harness_tools::{is_process_alive, ToolsError};
use serde_json::json;

use super::support::Scripts;

/// Says that it runs in `pid.txt` and writes `late.txt` after 30 s.
const SLOW: &str = "const fs = require('node:fs');
    fs.writeFileSync('pid.tmp', String(process.pid));
    fs.renameSync('pid.tmp', 'pid.txt');
    setTimeout(() => fs.writeFileSync('late.txt', 'late'), 30000);";

/// Runs `node slow.cjs` under a time limit that grows until the command had the time to start. When the limit has passed,
/// the command must be gone.
fn cut_short<T>(scripts: &mut Scripts, mut run: impl FnMut(&mut Scripts, u64) -> T) -> T {
    scripts.write("slow.cjs", SLOW);
    scripts.value("return 'the runner is up';");
    let pid = scripts.workspace.join("pid.txt");
    let result = [1_500, 6_000, 25_000].into_iter().find_map(|limit| {
        let result = run(scripts, limit);
        pid.exists().then_some(result)
    });
    let pid = fs::read_to_string(&pid).expect("the command started").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while is_process_alive(pid) {
        assert!(Instant::now() < deadline, "the command outlives its time limit");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!scripts.workspace.join("late.txt").exists(), "the command ran to its end");
    result.unwrap()
}

#[test]
fn a_command_ends_at_its_own_limit_and_the_script_goes_on() {
    let mut scripts = Scripts::new();
    let value = cut_short(&mut scripts, |scripts, limit| {
        scripts.value(&format!(
            "const slow = await h.bash('node slow.cjs', {{ timeout_ms: {limit} }});
            return [slow.status, slow.timed_out, typeof slow.job_id, 'background' in slow];"
        ))
    });
    // The id is that of a command which has ended, not of one that goes on in the background.
    assert_eq!(value, json!(["timed_out", true, "string", false]));
}

#[test]
fn the_limit_of_a_script_ends_its_command_and_the_next_script_runs() {
    let mut scripts = Scripts::new();
    let outcome = cut_short(&mut scripts, |scripts, limit| {
        let code = "return await h.bash('node slow.cjs', { timeout_ms: 60000 });";
        scripts.runner.exec("limited", code, Some(limit), None, &mut scripts.gateway)
    });
    let code = match outcome {
        Ok(outcome) => outcome.error.expect("the script was cut short").code,
        Err(ToolsError::RunCode { code, .. }) => code,
        Err(other) => panic!("expected TIMEOUT, got {other:?}"),
    };
    assert_eq!(code, "TIMEOUT");
    assert_eq!(scripts.value("return 'next';"), "next");
}

#[cfg(unix)]
#[test]
fn a_command_runs_in_bash_and_takes_its_background_children_along() {
    let mut scripts = Scripts::new();
    let value = scripts.value(
        r#"const ok = await h.bash('test -n "${BASH_VERSION:?}" && printf "stdout\n"; printf "stderr\n" >&2');
        const slow = await h.bash('(echo child-ready; sleep 3; echo late > late.txt) & wait', { timeout_ms: 1000 });
        return [ok.status, ok.output, slow.status, slow.stdout];"#,
    );
    assert_eq!(value, json!(["succeeded", "stdout\nstderr", "timed_out", "child-ready\n"]));
    thread::sleep(Duration::from_secs(3));
    assert!(!scripts.workspace.join("late.txt").exists());
}

#[cfg(unix)]
#[test]
fn a_pipeline_fails_with_its_first_command_only_when_asked_to() {
    let mut scripts = Scripts::new();
    let value = scripts.value(
        r#"const asked = await h.sh('(printf "out"; printf "err" >&2; exit 7) | cat', { pipefail: true });
        const plain = await h.sh('false | cat');
        const early = await h.bash('yes | head -n1');
        const words = await h.sh('echo "FAILED tests: 0"', { pipefail: true });
        const other = await h.sh('true', { shell: 'sh', pipefail: true }).catch((error) => error.code);
        return [asked, plain.status, early.status, words.status, other];"#,
    );
    let asked = &value[0];
    let shown = [&asked["status"], &asked["exit_code"], &asked["stdout"], &asked["stderr"]];
    assert_eq!(shown, [&json!("failed"), &json!(7), &json!("out"), &json!("err")]);
    assert!(asked.get("output").is_none());
    assert_eq!(value.as_array().unwrap()[1..], ["succeeded", "succeeded", "succeeded", "INVALID_ARGUMENT"]);
}

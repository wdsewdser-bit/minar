//! h.verify_targets: the chosen tests, their result, and what may run beside them.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use harness_tools::gateway::KeeperVerification;
use harness_tools::{CancelToken, ToolGateway, ToolsError};
use harness_types::features::tool_surface_for_features;
use harness_types::HarnessFeatures;
use serde_json::json;

use super::support::Scripts;

#[test]
fn checks_and_proofs_are_offered_only_with_their_features() {
    let names = |features: &HarnessFeatures| -> Vec<String> {
        let surface = tool_surface_for_features(features);
        surface["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect()
    };
    let classic = HarnessFeatures::vanilla_classic();
    let with_both = HarnessFeatures { targeted_verify: true, proof_carrying_patch: true, ..classic.clone() };
    let mut added = names(&with_both);
    added.retain(|name| !names(&classic).contains(name));
    assert_eq!(added, ["verify_targets", "patch_proof"]);

    let mut scripts = Scripts::new();
    for call in ["verify_targets({ targets: ['tests/test_a.py'] })", "patch_proof({ paths: ['src/a.py'] })"] {
        let error = scripts.run(&format!("return await h.{call};")).error.unwrap();
        assert!(error.message.contains("CAPABILITY_UNSUPPORTED"), "{call}: {error:?}");
    }
}

#[test]
fn a_passed_check_lists_its_tests_and_keeps_its_output() {
    let mut scripts = Scripts::with_pytest();
    scripts.pytest_reports(json!({ "out": "collected 2 items\n\ntests\\test_a.py::test_one PASSED [ 50%]\n\
        tests\\test_a.py::test_two PASSED [100%]\n\n=== 2 passed in 0.02s ===\n" }));
    let value = scripts.value(
        "const check = await h.verify_targets(['tests/test_a.py::test_one', 'tests/test_a.py::test_two']);
        return { check, output: await h.evidence_slice({ handle: check.evidence_handle }) };",
    );
    let check = &value["check"];
    assert_eq!(check["status"], "passed");
    assert_eq!(check["passed_targets"], json!(["tests/test_a.py::test_one", "tests/test_a.py::test_two"]));
    assert_eq!(check["failed_targets"], json!([]));
    assert_eq!(check["baseline"], "unknown");
    assert!(check.get("new_failures").is_none() && check.get("baseline_changes").is_none());
    let output = &value["output"];
    assert!(output["text"].as_str().unwrap().contains("2 passed in 0.02s"));
    for flag in
        ["stdout_truncated", "stderr_truncated", "stdout_lossy", "stderr_lossy", "streams_merged_not_interleaved"]
    {
        assert_eq!(output[flag], false, "{flag}");
    }
}

#[test]
fn a_failed_check_shows_the_source_at_the_failure() {
    let mut scripts = Scripts::with_pytest();
    scripts.write("pkg/tests/test_calc.py", "assert False  # correct source\n");
    scripts.write("tests/test_calc.py", "assert True  # unrelated\n");
    scripts.pytest_reports(json!({ "exit": 1, "out": "collected 1 item\ntests/test_calc.py::test_x FAILED [100%]\n\
        === FAILURES ===\n___ test_x ___\nE       assert False\ntests/test_calc.py:1: AssertionError\n\
        === 1 failed in 0.01s ===\n" }));
    let check =
        scripts.value("return await h.verify_targets({ cwd: 'pkg', targets: ['tests/test_calc.py::test_x'] });");
    assert_eq!(check["status"], "failed");
    let frame = &check["trace_bundle"]["frames"][0];
    assert_eq!(frame["path"], "pkg/tests/test_calc.py");
    assert_eq!(frame["lines"], json!(["1: assert False  # correct source"]));
}

#[test]
fn a_check_ends_at_its_time_limit_and_does_not_begin_once_it_is_cancelled() {
    let mut scripts = Scripts::with_pytest();
    scripts.pytest_reports(json!({ "waits": true }));
    let check = scripts.value("return await h.verify_targets(['tests/test_a.py::test_slow'], 150);");
    assert_eq!((&check["status"], &check["timed_out"]), (&json!("timed_out"), &json!(true)));
    let cancel = CancelToken::new();
    cancel.cancel();
    let args = json!({"targets": ["tests/test_a.py::test_slow"]});
    let late = scripts.gateway.verify_targets_from_args(&args, Some(cancel));
    assert!(matches!(late, Err(ToolsError::Cancelled(_))), "{late:?}");
}

#[test]
fn a_check_keeps_writes_out_but_not_reads() {
    let scripts = Scripts::with_pytest();
    scripts.write("a.txt", "text");
    scripts.pytest_reports(json!({ "waits": true, "out": "=== 1 passed in 0.10s ===\n" }));
    let write_lock = scripts.gateway.write_lock();
    let gateway = Arc::new(Mutex::new(scripts.gateway));
    let check = thread::spawn({
        let gateway = Arc::clone(&gateway);
        move || {
            let args = json!({"targets": ["tests/test_a.py::test_one"], "timeout_ms": 60_000});
            ToolGateway::verify_targets_shared(&gateway, &args, None)
        }
    });
    let started = scripts.dir.path().join("started");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.is_file() && !check.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let in_progress = started.is_file();
    let exclusive = write_lock.try_lock().is_err();
    let read = gateway.try_lock().ok().map(|mut gw| gw.call_tool("read", json!({"path": "a.txt"})).is_ok());
    std::fs::write(scripts.dir.path().join("go"), "").unwrap();
    let result = check.join().unwrap().unwrap();
    assert_eq!((in_progress, exclusive, read), (true, true, Some(true)));
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(gateway.lock().unwrap().last_verify_result(), Some(&result));
    assert!(write_lock.try_lock().is_ok());
}

/// The next process takes a check up again after a hot switch.
#[test]
fn a_check_in_the_keeper_is_started_once_and_judged_by_the_files_of_its_start() {
    let scripts = Scripts::with_pytest();
    scripts.write("src/a.py", "x = 1\n");
    scripts.write("tests/test_a.py", "def test_one(): pass\n");
    let mut parent = scripts.gateway.fork_for_keeper(scripts.gateway.features().clone());
    let gateway = Mutex::new(scripts.gateway);
    let args = json!({"targets": ["tests/test_a.py::test_one"], "require_exact": true, "proof_paths": ["src/a.py"]});
    let mut saved = String::new();
    let switched = ToolGateway::verify_targets_keeper(&gateway, &args, CancelToken::new(), None, |check, command| {
        let (command, _) = command.expect("the first process starts it");
        assert!(command.contains("tests/test_a.py::test_one"), "{command}");
        assert!(gateway.try_lock().is_ok(), "other calls go on");
        saved = serde_json::to_string(check).unwrap();
        Err(ToolsError::Cancelled("hot switch".to_owned()))
    });
    assert!(matches!(switched, Err(ToolsError::Cancelled(_))), "{switched:?}");

    let saved: KeeperVerification = serde_json::from_str(&saved).unwrap();
    let resume = || {
        ToolGateway::verify_targets_keeper(&gateway, &args, CancelToken::new(), Some(&saved), |_, command| {
            assert!(command.is_none(), "it has been started");
            let report = "collected 1 item\ntests/test_a.py::test_one PASSED [100%]\n=== 1 passed in 0.01s ===\n";
            Ok(serde_json::from_value(json!({
                "job_id": "j", "status": "succeeded", "exit_code": 0, "timed_out": false, "cancelled": false,
                "compressed": false, "stdout": report, "stderr": "", "output": report, "stdout_lossy": false,
                "stderr_lossy": false, "duration_ms": 5,
            }))
            .unwrap())
        })
        .unwrap()
    };
    let result = resume();
    assert_eq!(result.status, "passed");
    assert!(result.revision.as_ref().unwrap().receipt_id.is_some());
    assert_eq!(gateway.lock().unwrap().last_verify_result(), Some(&result));
    parent.accept_foreground_verification(&gateway.lock().unwrap());
    assert_eq!(parent.last_verify_result(), Some(&result));

    std::fs::write(scripts.workspace.join("src/a.py"), "x = 2\n").unwrap();
    let late = resume();
    assert_eq!((late.status.as_str(), late.revision.unwrap().stale_paths), ("incomplete", vec!["src/a.py".to_owned()]));
}

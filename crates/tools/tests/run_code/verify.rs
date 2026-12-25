//! h.verify_targets: the chosen tests, their result, and what may run beside them.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use harness_tools::ToolGateway;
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
        const output = await h.evidence_slice({ ref: check.output_ref, offset: 0, limit: 8192 });
        return { check, output: output.text };",
    );
    let check = &value["check"];
    assert_eq!(check["status"], "passed");
    assert_eq!(check["passed_targets"], json!(["tests/test_a.py::test_one", "tests/test_a.py::test_two"]));
    assert_eq!(check["failed_targets"], json!([]));
    assert_eq!(check["baseline"], "unknown");
    assert!(check.get("new_failures").is_none() && check.get("baseline_changes").is_none());
    assert!(value["output"].as_str().unwrap().contains("2 passed in 0.02s"));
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
fn a_check_ends_at_its_time_limit() {
    let mut scripts = Scripts::with_pytest();
    scripts.pytest_reports(json!({ "waits": true }));
    let check = scripts.value("return await h.verify_targets(['tests/test_a.py::test_slow'], 150);");
    assert_eq!((&check["status"], &check["timed_out"]), (&json!("timed_out"), &json!(true)));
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

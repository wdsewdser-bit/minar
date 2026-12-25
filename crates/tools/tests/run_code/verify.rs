//! Targeted verification: the chosen tests, their result, and what may run beside them.

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use harness_tools::{RunCodeConfig, RunCodeRunner, ToolGateway};
use harness_types::HarnessFeatures;

use super::support::new_gateway_harness;
#[cfg(unix)]
use super::support::write_executable_script;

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

    // 3. All passed + unknown baseline + evidence_slice
    let pass_res = runner
        .exec(
            "p3-pass",
            r#"
                const res = await h.verify_targets({
                    targets: ["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"]
                });
                const slice = await h.evidence_slice({ ref: res.output_ref, offset: 0, limit: 8192 });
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
    assert_eq!(pr["baseline"], "unknown");
    assert!(pr.get("new_failures").is_none());
    assert!(pr.get("baseline_changes").is_none());
    assert_eq!(pr["passed_targets"], serde_json::json!(["tests/test_suite.py::test_a", "tests/test_suite.py::test_b"]));
    assert_eq!(pr["failed_targets"], serde_json::json!([]));
    assert!(pass_res.value["sliceText"].as_str().unwrap().contains("2 passed in 0.02s"));

    // 4. New failure + baseline still_red preserved
    let new_fail_res = runner
        .exec(
            "p3-new-fail",
            r#"return await h.verify_targets({
                targets: ["tests/test_suite.py::test_ok", "tests/test_suite.py::test_old_fail", "tests/test_suite.py::test_new_fail"],
                baseline_failures: ["tests\\test_suite.py::test_old_fail", "tests\\test_suite.py::test_unrun_base"]
            });"#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(new_fail_res.ok);
    let nf = &new_fail_res.value;
    assert_eq!(nf["status"], "failed");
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

//! What the report of pytest means for the chosen tests.

use serde_json::json;

use super::*;

const ONE: &str = "tests/test_a.py::test_one";
const TWO: &str = "tests/test_a.py::TestCases::test_two[p1]";

/// The report of `pytest -v` about these tests, as it writes it to a pipe. Its configuration is in a directory above.
fn report(cases: &[(&str, &str)], counts: &str) -> String {
    let lines: String = cases.iter().map(|(id, state)| format!("{id} {state} [ 50%]\n")).collect();
    let rootdir = if cfg!(windows) { r"C:\above" } else { "/above" };
    format!(
        "=== test session starts ===\nrootdir: {rootdir}\nconfigfile: pytest.ini\ncollecting ... collected {} items\n\n\
         {lines}\n=== {counts} in 0.01s ===\n",
        cases.len()
    )
}

/// The result of a check in `root` whose process ended as `process` says; without a word it succeeded in silence.
fn checked_in(root: &Path, features: &HarnessFeatures, args: Value, process: Value) -> VerifyTargetsResult {
    let options = parse_verify_targets_args(&args, None).unwrap();
    let (_, _, plan) = prepare_verify_targets(root, options).unwrap();
    let mut bash = json!({"job_id":"j", "status":"succeeded", "exit_code":0, "timed_out":false, "cancelled":false,
        "compressed":false, "stdout":"", "stderr":"", "output":"", "stdout_lossy":false, "stderr_lossy":false,
        "duration_ms":5});
    for (name, value) in process.as_object().unwrap() {
        bash[name] = value.clone();
    }
    finish_verify_targets(root, features, plan, serde_json::from_value(bash).unwrap()).unwrap()
}

fn checked(args: Value, process: Value) -> VerifyTargetsResult {
    checked_in(tempfile::tempdir().unwrap().path(), &HarnessFeatures::default(), args, process)
}

#[test]
fn a_result_lists_every_failure_but_only_the_first_passed_tests() {
    let ids = |from: usize, to: usize| (from..to).map(|i| format!("tests/test_a.py::test_{i}")).collect::<Vec<_>>();
    let (passed, failed) = (ids(0, MAX_LISTED_TARGETS + 6), ids(100, 170));
    let cases: Vec<_> = passed
        .iter()
        .map(|id| (id.as_str(), "PASSED"))
        .chain(failed.iter().map(|id| (id.as_str(), "FAILED")))
        .collect();
    let out = report(&cases, "70 failed, 70 passed");
    let result = checked(json!({"targets": ["tests/test_a.py"]}), json!({"stdout": out, "exit_code": 1}));
    assert_eq!((result.counts.passed, result.counts.failed), (70, 70));
    assert_eq!((result.passed_targets.len(), result.omitted_targets), (MAX_LISTED_TARGETS, Some(6)));
    assert_eq!((result.failed_targets, result.failure_snippets.len()), (failed, MAX_FAILURE_ITEMS));
}

#[test]
fn an_exact_check_passes_only_if_the_report_shows_every_test_passing() {
    use ExactIncompleteReason::*;
    let two_is = |state: &str, counts: &str| report(&[(ONE, "PASSED"), (TWO, state)], counts);
    let good = two_is("PASSED", "2 passed");
    let without = |text: &str| good.lines().filter(|line| !line.contains(text)).collect::<Vec<_>>().join("\n");
    let out = |text: &str| json!({ "stdout": text });
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("pkg")).unwrap();
    for (name, process, status, reason) in [
        ("both passed", out(&good), "passed", None),
        ("skipped", out(&two_is("SKIPPED", "1 passed, 1 skipped")), "incomplete", Some(NotAllPassed)),
        ("failed as expected", out(&two_is("XFAIL", "1 passed, 1 xfailed")), "incomplete", Some(NotAllPassed)),
        ("passed unexpectedly", out(&two_is("XPASS", "1 passed, 1 xpassed")), "incomplete", Some(NotAllPassed)),
        (
            "two states of one test",
            out(&report(&[(ONE, "PASSED"), (TWO, "PASSED"), (ONE, "SKIPPED")], "2 passed")),
            "incomplete",
            Some(NotAllPassed),
        ),
        ("another parameter", out(&good.replace("[p1]", "[p2]")), "incomplete", Some(MissingTargets)),
        ("only the count", out(&without("::")), "incomplete", Some(MissingTargets)),
        (
            "a test that was not asked for",
            out(&report(&[(ONE, "PASSED"), (TWO, "PASSED"), ("tests/test_a.py::test_more", "PASSED")], "3 passed")),
            "incomplete",
            Some(InconsistentReport),
        ),
        ("no count", out(&without("passed in")), "incomplete", Some(OutputIncomplete)),
        ("cut output", json!({"stdout": good, "stdout_truncated": true}), "incomplete", Some(OutputIncomplete)),
        ("cut errors", json!({"stdout": good, "stderr_truncated": true}), "incomplete", Some(OutputIncomplete)),
        ("report on stderr", json!({"stderr": good}), "incomplete", Some(OutputIncomplete)),
        (
            "failed",
            json!({"stdout": two_is("FAILED", "1 failed, 1 passed"), "exit_code": 1}),
            "failed",
            Some(NotAllPassed),
        ),
        ("no such test", json!({"stdout": "collected 0 items\n", "exit_code": 5}), "no_match", Some(OutputIncomplete)),
        (
            "too slow",
            json!({"status": "timed_out", "timed_out": true, "exit_code": null}),
            "timed_out",
            Some(OutputIncomplete),
        ),
    ] {
        // The names in a report start at the directory that pytest was started in, wherever that is.
        for cwd in [".", "pkg"] {
            let args = json!({"targets": [ONE, TWO], "require_exact": true, "cwd": cwd});
            let result = checked_in(root.path(), &HarnessFeatures::default(), args, process.clone());
            assert_eq!(result.status, status, "{name} in {cwd}: {result:?}");
            assert_eq!(result.exact.unwrap().incomplete_reason, reason, "{name} in {cwd}");
            assert_eq!(result.output_truncated, name.starts_with("cut "), "{name}");
        }
    }
}

#[test]
fn a_check_by_selector_passes_with_skipped_tests() {
    let out = report(&[(ONE, "PASSED"), (TWO, "SKIPPED")], "1 passed, 1 skipped");
    let result = checked(json!({"targets": [ONE, TWO]}), json!({ "stdout": out }));
    assert_eq!((result.status.as_str(), result.exact), ("passed", None));
}

#[test]
fn a_selector_without_a_test_is_no_pass() {
    for (out, exit_code, status, parsed_ok) in [
        ("collected 0 items\n\n=== no tests ran in 0.01s ===\n", 5, "no_match", true),
        ("collected 0 items\n", 0, "no_match", true),
        ("ERROR: not found: tests/test_a.py::test_one\n", 4, "no_match", false),
        ("collected 0 items / 1 error\n\n=== 1 error in 0.01s ===\n", 2, "failed", true),
    ] {
        let result = checked(json!({"targets": [ONE]}), json!({"stdout": out, "exit_code": exit_code}));
        assert_eq!((result.status.as_str(), result.parsed_ok), (status, parsed_ok), "{out}");
    }
}

#[test]
fn a_known_baseline_tells_new_failures_from_old_ones() {
    // On Windows pytest prints backslashes, and the baseline is often a copy of that.
    let id = |name: &str| format!("tests/test_a.py::{name}");
    let windows = |name: &str| format!(r"tests\test_a.py::{name}");
    let run = |cases: &[(&str, &str)], counts: &str, exit_code: i32, baseline: Option<Vec<String>>| {
        let cases: Vec<_> = cases.iter().map(|(name, state)| (windows(name), *state)).collect();
        let cases: Vec<_> = cases.iter().map(|(id, state)| (id.as_str(), *state)).collect();
        let args = json!({"targets": ["tests/test_a.py"], "baseline_failures": baseline});
        checked(args, json!({"stdout": report(&cases, counts), "exit_code": exit_code}))
    };
    let mixed = [("test_ok", "PASSED"), ("test_fixed", "PASSED"), ("test_old", "FAILED"), ("test_new", "FAILED")];
    let baseline = vec![windows("test_old"), id("test_fixed"), windows("test_gone")];
    let result = run(&mixed, "2 failed, 2 passed", 1, Some(baseline));
    assert_eq!((result.status.as_str(), result.baseline.as_str()), ("failed", "known"));
    assert_eq!(result.new_failures, Some(vec![id("test_new")]));
    let (turned_green, still_red, not_run) = (vec![id("test_fixed")], vec![id("test_old")], vec![id("test_gone")]);
    assert_eq!(result.baseline_changes, Some(BaselineChanges { turned_green, still_red, not_run }));

    let result = run(&[("test_fixed", "PASSED")], "1 passed", 0, Some(vec![id("test_fixed")]));
    assert_eq!((result.status.as_str(), result.new_failures), ("passed", Some(Vec::new())));

    let result = run(&mixed, "2 failed, 2 passed", 1, None);
    assert_eq!((result.baseline.as_str(), result.new_failures, result.baseline_changes), ("unknown", None, None));
}

#[test]
fn the_place_of_a_failure_is_below_the_directory_that_pytest_ran_in() {
    let root = tempfile::tempdir().unwrap();
    for file in ["pkg/tests/test_calc.py", "tests/test_calc.py"] {
        let file = root.path().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "assert False\n").unwrap();
    }
    let features = HarnessFeatures { trace_bundling: true, ..HarnessFeatures::default() };
    let cwd = resolve_workspace_cwd(root.path(), Some("pkg")).unwrap();
    let relative = "tests/test_calc.py".to_owned();
    for (rootdir, place) in [
        (Some(cwd.as_path()), relative.clone()),
        (cwd.parent(), relative.clone()),
        (None, relative.clone()),
        (Some(cwd.as_path()), cwd.join(&relative).display().to_string()),
    ] {
        let rootdir = rootdir.map(|path| format!("rootdir: {}\n", path.display())).unwrap_or_default();
        let out = format!(
            "{rootdir}collected 1 item\ntests/test_calc.py::test_x FAILED [100%]\n=== FAILURES ===\n\
             ___ test_x ___\nE       assert False\n{place}:1: AssertionError\n=== 1 failed in 0.01s ===\n"
        );
        let args = json!({"cwd": "pkg", "targets": ["tests/test_calc.py::test_x"]});
        let result = checked_in(root.path(), &features, args, json!({"stdout": out, "exit_code": 1}));
        assert_eq!(result.status, "failed", "{out}");
        let [failure] = &result.failure_snippets[..] else { panic!("{result:?}") };
        assert_eq!((failure.path.as_deref(), failure.line), (Some("pkg/tests/test_calc.py"), Some(1)), "{out}");
    }
}

#[test]
fn a_check_refuses_what_is_no_test_and_every_other_pytest() {
    let root = tempfile::tempdir().unwrap();
    for (args, reason) in [
        (json!({"targets": []}), "non-empty 'targets'"),
        (json!({"targets": [ONE], "pytest_bin": "other"}), "host's pytest executable"),
        (json!({"targets": [ONE], "timeout_ms": 0}), "timeout_ms must be >= 1"),
        (json!({"targets": [ONE, " "]}), "entries must be non-empty"),
        (json!({"targets": ["tests & del x"]}), "disallowed shell characters"),
        (json!({"targets": ["tests/test_a.py"], "require_exact": true}), "require_exact expects pytest node IDs"),
        (json!({"targets": [ONE, format!("./{ONE}")], "require_exact": true}), "duplicate require_exact test node"),
    ] {
        let options = parse_verify_targets_args(&args, None);
        let error = options.and_then(|options| prepare_verify_targets(root.path(), options)).err().unwrap();
        assert!(error.to_string().contains(reason), "{args}: {error}");
    }
}

#[test]
fn pytest_is_asked_to_name_every_test() {
    let root = tempfile::tempdir().unwrap();
    let command =
        |args: Value| prepare_verify_targets(root.path(), parse_verify_targets_args(&args, None).unwrap()).unwrap().0;
    let quoted = if cfg!(windows) { format!("\"{ONE}\"") } else { format!("'{ONE}'") };
    assert_eq!(command(json!({"targets": [format!(" {ONE} ")]})), format!("pytest -v {quoted}"));
    assert_eq!(command(json!({"targets": [ONE], "require_exact": true})), format!("pytest -v -- {quoted}"));
}

//! h.patch_proof: a check that passed, bound to the bytes it ran on.

use std::fs;

use harness_store::{Store, StoreConfig};
use harness_tools::ToolGateway;
use harness_types::{SessionId, WorkspaceId};
use serde_json::{json, Value};

use super::support::Scripts;

/// A workspace whose pytest passes the test of src/mod.py.
fn patched() -> Scripts {
    let scripts = Scripts::with_pytest();
    scripts.write("src/mod.py", "def add(a, b):\n    return a + b\n");
    scripts.write("tests/test_mod.py", "def test_add(): assert True\n");
    scripts.pytest_reports(passes());
    scripts
}

fn passes() -> Value {
    json!({ "out": "rootdir: /above\ncollecting ... collected 1 item\n\n\
        tests/test_mod.py::test_add PASSED [100%]\n\n=== 1 passed in 0.01s ===\n" })
}

fn check(scripts: &mut Scripts) -> Value {
    let args =
        json!({"targets": ["tests/test_mod.py::test_add"], "require_exact": true, "proof_paths": ["src/mod.py"]});
    scripts.gateway.call_tool("verify_targets", args).unwrap()
}

/// The proof of a check that passed.
fn proven() -> (Scripts, Value) {
    let mut scripts = patched();
    check(&mut scripts);
    let proof = scripts.gateway.call_tool("patch_proof", json!({"paths": ["src/mod.py"]})).unwrap();
    assert_eq!(proof["valid"], true, "{proof}");
    (scripts, proof)
}

#[test]
fn a_proof_binds_the_patch_to_the_check_that_passed() {
    let value = patched().value(
        "const check = await h.verify_targets({ targets: ['tests/test_mod.py::test_add'], require_exact: true,
            proof_paths: ['src/mod.py'] });
        const proof = await h.patch_proof({ paths: ['src/mod.py'], diff_summary: 'add impl' });
        return { check, proof, again: await h.patch_proof({ action: 'verify', patch_id: proof.patch_id }) };",
    );
    let (check, proof, again) = (&value["check"], &value["proof"], &value["again"]);
    assert_eq!(check["revision"]["state"], "bound");
    assert_eq!(check["revision"]["receipt_id"], proof["receipt_id"]);
    assert_eq!(proof["valid"], true, "{value}");
    assert_eq!(proof["diff_summary"], "add impl");
    assert_eq!(proof["unverified_items"], json!(["full_suite_regression_not_run"]));
    let files: Vec<_> = proof["file_versions"].as_array().unwrap().iter().map(|file| &file["path"]).collect();
    assert_eq!(files, ["src/mod.py", "tests/test_mod.py"]);
    assert!(proof["proof_ref"]["blake3"].is_string());
    assert_eq!((&again["valid"], &again["version_matches"]), (&json!(true), &json!(true)));
    for scope in [&proof["verify"]["scope_note"], &again["scope_note"]] {
        assert!(scope.as_str().unwrap().contains("not the full suite"));
    }
}

#[test]
fn a_proof_outlives_the_process_but_not_its_session() {
    let (scripts, proof) = proven();
    let session = "SELECT workspace_id, id FROM session";
    let store = scripts.gateway.journal().store();
    let (workspace, session): (String, String) =
        store.read_with(|db| Ok(db.query_row(session, [], |row| Ok((row.get(0)?, row.get(1)?)))?)).unwrap();
    let features = scripts.gateway.features().clone();
    drop(scripts.gateway);

    let mut config = StoreConfig::new(scripts.dir.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let mut gateway = ToolGateway::new(&scripts.workspace, Store::open(config).unwrap(), features);
    let verify = json!({"action": "verify", "patch_id": proof["patch_id"]});
    gateway.attach_session(WorkspaceId::new(workspace.clone()), SessionId::new(session));
    assert_eq!(gateway.call_tool("patch_proof", verify.clone()).unwrap()["valid"], true);
    gateway.attach_session(WorkspaceId::new(workspace), SessionId::new("other-session"));
    let error = gateway.call_tool("patch_proof", verify).unwrap_err();
    assert!(error.to_string().contains("not available in this session"), "{error}");
}

#[test]
fn a_changed_missing_or_added_file_ends_a_proof() {
    let (mut scripts, proof) = proven();
    let verify = json!({"action": "verify", "patch_id": proof["patch_id"]});
    for (path, text, reason) in [
        ("src/mod.py", Some("def add(a, b):\n    return a + b + 1\n"), "modified"),
        ("tests/test_mod.py", Some("def test_add(): assert False\n"), "modified"),
        ("tests/test_mod.py", None, "missing"),
        ("tests/conftest.py", Some("# local fixtures"), "configuration_added"),
    ] {
        let file = scripts.workspace.join(path);
        let set =
            |text: Option<&str>| text.map_or_else(|| fs::remove_file(&file), |text| fs::write(&file, text)).unwrap();
        let before = fs::read_to_string(&file).ok();
        set(text);
        let changed = scripts.gateway.call_tool("patch_proof", verify.clone()).unwrap();
        assert_eq!((&changed["valid"], &changed["version_matches"]), (&json!(false), &json!(false)), "{changed}");
        let stale = &changed["stale_files"][0];
        assert_eq!((&stale["path"], &stale["reason"]), (&json!(path), &json!(reason)));
        assert_eq!(changed["invalidated_reason"], format!("file_version_changed: {path}"));
        set(before.as_deref());
        assert_eq!(scripts.gateway.call_tool("patch_proof", verify.clone()).unwrap()["valid"], true, "{path} is back");
    }
}

#[test]
fn an_old_pass_proves_nothing_about_new_bytes() {
    let (mut scripts, proof) = proven();
    scripts.write("src/mod.py", "def add(a, b):\n    return a + b + 1\n");
    let args = json!({"paths": ["src/mod.py"], "receipt_id": proof["receipt_id"]});
    let late = scripts.gateway.call_tool("patch_proof", args).unwrap();
    assert_eq!(late["valid"], false);
    assert_eq!(late["file_versions"], proof["file_versions"]);
}

#[test]
fn a_file_that_changes_during_the_check_leaves_no_receipt() {
    let mut scripts = patched();
    let mut report = passes();
    report["changes"] = json!("src/mod.py");
    scripts.pytest_reports(report);
    let check = check(&mut scripts);
    assert_eq!(check["status"], "incomplete");
    assert_eq!(check["revision"], json!({"state": "changed", "file_count": 2, "stale_paths": ["src/mod.py"]}));
    let error = scripts.gateway.call_tool("patch_proof", json!({"paths": ["src/mod.py"]})).unwrap_err();
    assert!(error.to_string().contains("needs a host receipt"), "{error}");
}

#[test]
fn a_proof_is_made_only_from_a_receipt_that_covers_its_files() {
    let (mut scripts, proof) = proven();
    scripts.write("src/other.py", "x = 1\n");
    let outside = scripts.dir.path().join("outside.py");
    fs::write(&outside, "x = 1\n").unwrap();
    let receipt = &proof["receipt_id"];
    for (args, reason) in [
        (json!({"paths": ["src/mod.py"], "verify_result": {"status": "passed"}}), "not an inline verification result"),
        (json!({"action": "verify", "proof": proof}), "not an inline verification result"),
        (json!({"action": "verify", "patch_id": "evh_missing"}), "not available in this session"),
        (json!({"paths": ["src/mod.py"], "receipt_id": "evh_missing"}), "not available in this session"),
        (json!({"paths": ["src/other.py"], "receipt_id": receipt}), "src/other.py was not covered when this check ran"),
        (json!({"paths": [outside], "receipt_id": receipt}), "outside.py"),
    ] {
        let error = scripts.gateway.call_tool("patch_proof", args.clone()).unwrap_err();
        assert!(error.to_string().contains(reason), "{args}: {error}");
    }
}

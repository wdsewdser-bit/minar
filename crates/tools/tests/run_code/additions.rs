//! What a result can carry besides: source beside a trace, proof of a patch, facts of a receipt.

use std::fs;

use harness_store::{Store, StoreConfig};
use harness_tools::{RunCodeConfig, RunCodeRunner, ToolGateway, ToolsError};
use harness_types::HarnessFeatures;

use super::support::new_gateway_harness;
#[cfg(unix)]
use super::support::write_executable_script;

#[test]
fn p3_72_trace_bundling_off_byte_identical_on_extracts_clamps_and_rejects_outside() {
    use harness_types::features::tool_surface_for_features;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("outside_secret.py");
    fs::write(
        &outside_file,
        "SECRET_TOKEN = 'do-not-leak-outside'
",
    )
    .unwrap();

    fs::create_dir_all(root.join("src")).unwrap();
    let app_src = (1..=12)
        .map(|i| if i == 7 { "    return 1 / 0  # boom_here".to_owned() } else { format!("def line_{i}(): pass") })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("src/app.py"), &app_src).unwrap();

    let combined = format!(
        "Traceback (most recent call last):\n  File \"{}\", line 1, in <module>\n  File \"/usr/lib/python3.11/site-packages/pkg/helper.py\", line 12, in wrap\n  File \"src/app.py\", line 7, in line_7\nZeroDivisionError: division by zero\n",
        outside_file.display().to_string().replace('\\', "/")
    );
    let output_ref = harness_types::BlobRef::from_bytes(combined.as_bytes(), "text/plain; charset=utf-8");
    let raw_fail = serde_json::json!({
        "status": "failed",
        "exit_code": 1,
        "stdout": "",
        "stderr": combined,
        "output": combined,
        "output_ref": output_ref,
        "compressed": false,
        "timed_out": false,
        "cancelled": false,
        "stdout_truncated": false,
        "stderr_truncated": false,
        "stdout_lossy": false,
        "stderr_lossy": false,
        "cleanup_incomplete": false,
    });

    // 1. Flag off (default): byte-identical output and schema
    let mut off = HarnessFeatures::vanilla_classic();
    assert!(!off.trace_bundling);
    let schema_off = tool_surface_for_features(&off);
    let proj_off = harness_tools::project_tool_result_with_context("bash", &raw_fail, &off, Some(root));
    assert_eq!(proj_off, harness_tools::project_tool_result("bash", &raw_fail));

    // 2. Flag on: extracts in-workspace frame with line numbers + rev + evidence_ref,
    //    folds external frame, and rejects outside-workspace path without reading it.
    off.trace_bundling = true;
    let schema_on = tool_surface_for_features(&off);
    assert_eq!(serde_json::to_vec(&schema_off).unwrap(), serde_json::to_vec(&schema_on).unwrap());

    let proj_on = harness_tools::project_tool_result_with_context("bash", &raw_fail, &off, Some(root));
    let bundle = &proj_on["trace_bundle"];
    assert_eq!(bundle["folded_external_frames"], 1);
    assert_eq!(bundle["rejected_outside_frames"], 1);
    assert_eq!(bundle["evidence_ref"]["blake3"], output_ref.blake3);
    let frames = bundle["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["path"], "src/app.py");
    assert_eq!(frames[0]["line"], 7);
    assert_eq!(frames[0]["rev_short"].as_str().unwrap().len(), 8);
    let lines_joined = serde_json::to_string(&frames[0]["lines"]).unwrap();
    assert!(lines_joined.contains("7:     return 1 / 0  # boom_here"), "lines_joined={lines_joined}");
    assert!(!serde_json::to_string(bundle).unwrap().contains("do-not-leak-outside"));
}

#[test]
fn p3_72_trace_bundling_reads_verify_targets_failure_snippet_fields() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("tests")).unwrap();
    let src = (1..=14)
        .map(|i| if i == 12 { "    assert 1 == 2".to_owned() } else { format!("x_{i} = {i}") })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("tests/test_calc.py"), src).unwrap();

    let raw = serde_json::json!({
        "status": "failed",
        "failure_snippets": [{
            "id": "tests/test_calc.py::test_x",
            "path": "tests/test_calc.py",
            "line": 12,
            "snippet": "assert 1 == 2"
        }, {
            "id": "tests/test_calc.py::test_no_line",
            "path": "tests/test_calc.py",
            "snippet": "tests/test_calc.py:1: an assertion string, not a frame"
        }]
    });
    let projected =
        harness_tools::project_trace_bundle("verify_targets", &raw, std::borrow::Cow::Borrowed(&raw), Some(root));
    let frames = projected["trace_bundle"]["frames"].as_array().expect("trace_bundle frames");
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["path"], "tests/test_calc.py");
    assert_eq!(frames[0]["line"], 12);
    assert!(serde_json::to_string(&frames[0]["lines"]).unwrap().contains("assert 1 == 2"));
}

#[test]
fn p3_73_proof_carrying_patch_off_byte_identical_on_binds_and_invalidates_on_change() {
    use harness_types::features::tool_surface_for_features;
    let (_dir, root_buf, mut gw) = new_gateway_harness();
    let root = root_buf.as_path();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join("src/mod.py"), "def add(a, b):\n    return a + b\n").unwrap();
    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert True\n").unwrap();

    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("escape.py");
    fs::write(&outside_file, "x = 1\n").unwrap();

    // Fake pytest script
    fs::write(
        root.join("mock_pytest_pp.js"),
        "const fs = require('node:fs');
if (fs.existsSync('mutate_during.txt')) fs.appendFileSync('src/mod.py', '# changed while checking');
console.log('============================= test session starts =============================');
console.log('collected 1 item');
console.log('tests/test_mod.py::test_add PASSED                                       [100%]');
console.log('============================== 1 passed in 0.01s ==============================');
process.exit(0);
",
    )
    .unwrap();
    let bin = if cfg!(windows) {
        fs::write(root.join("pytest_pp.cmd"), "@echo off\r\nnode mock_pytest_pp.js %*\r\n").unwrap();
        ".\\pytest_pp.cmd"
    } else {
        #[cfg(unix)]
        write_executable_script(&root.join("pytest_pp.sh"), "#!/bin/sh\nexec node mock_pytest_pp.js \"$@\"\n");
        "./pytest_pp.sh"
    };

    gw.set_pytest_bin(Some(bin.into()));
    // 1. Flag off: schema byte-identical and h.patch_proof rejected
    let off = HarnessFeatures::vanilla_classic();
    assert!(!off.proof_carrying_patch);
    let schema_off = tool_surface_for_features(&off);
    assert!(!schema_off["tools"].as_array().unwrap().iter().any(|t| t["name"] == "patch_proof"));

    gw.set_features(off.clone());
    let off_call = runner
        .exec(
            "pp-off",
            r#"
                try {
                    await h.patch_proof({ action: "create", paths: ["src/mod.py"] });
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

    // 2. Flag on: schema includes patch_proof in ClassicTools
    let mut on = HarnessFeatures::vanilla_classic();
    on.targeted_verify = true;
    on.proof_carrying_patch = true;
    let schema_on = tool_surface_for_features(&on);
    assert!(schema_on["tools"].as_array().unwrap().iter().any(|t| t["name"] == "patch_proof"));
    let mut off_cmp = on.clone();
    off_cmp.proof_carrying_patch = false;
    off_cmp.targeted_verify = false;
    assert_eq!(
        serde_json::to_vec(&tool_surface_for_features(&off_cmp)).unwrap(),
        serde_json::to_vec(&schema_off).unwrap()
    );

    // 3. Run verify_targets + create proof + verify proof + invalidate on file change
    gw.set_features(on.clone());
    let res = runner
        .exec(
            "pp-on",
            r#"
                const v = await h.verify_targets({ targets: ["tests/test_mod.py::test_add"],
                    require_exact: true, proof_paths: ["src/mod.py"] });
                const p = await h.patch_proof({ action: "create", paths: ["src/mod.py"], diff_summary: "add impl" });
                const c1 = await h.patch_proof({ action: "verify", patch_id: p.patch_id });
                return { v, p, c1 };
                "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(res.ok, "pp-on failed: {:?}", res.error);
    let proof = &res.value["p"];
    assert_eq!(res.value["v"]["revision"]["state"], "bound");
    assert_eq!(res.value["v"]["revision"]["receipt_id"], proof["receipt_id"]);
    assert_eq!(proof["valid"], true, "v={} proof={}", res.value["v"], proof);
    assert!(proof["verify"]["scope_note"].as_str().unwrap().contains("not the full suite"));
    assert!(proof["unverified_items"].as_array().unwrap().iter().any(|x| x == "full_suite_regression_not_run"));
    assert_eq!(proof["file_versions"][0]["path"], "src/mod.py");
    assert_eq!(proof["file_versions"][1]["path"], "tests/test_mod.py");
    assert!(proof["proof_ref"]["blake3"].as_str().is_some());

    let c1 = &res.value["c1"];
    assert_eq!(c1["valid"], true);
    assert_eq!(c1["version_matches"], true);
    assert!(c1["scope_note"].as_str().unwrap().contains("not the full suite"));

    // A new gateway and reopened store must resolve the same session's IDs.
    let (workspace_id, session_id): (String, String) = gw
        .journal()
        .store()
        .read_with(|db| {
            Ok(db.query_row("SELECT workspace_id,id FROM session LIMIT 1", [], |row| Ok((row.get(0)?, row.get(1)?)))?)
        })
        .unwrap();
    drop(gw);
    let mut cfg = StoreConfig::new(_dir.path().join("data"));
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let mut gw = ToolGateway::new(root, store, on);
    gw.set_pytest_bin(Some(bin.into()));
    gw.attach_session(
        harness_types::WorkspaceId::new(workspace_id.clone()),
        harness_types::SessionId::new(session_id.clone()),
    );
    let verify = serde_json::json!({ "action": "verify", "patch_id": proof["patch_id"] });
    assert_eq!(gw.call_tool("patch_proof", verify.clone()).unwrap()["valid"], true);

    // First-time additions count too: no config was present during the check.
    fs::write(root.join("tests/conftest.py"), "# local fixtures").unwrap();
    let added = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(added["valid"], false);
    assert_eq!(added["stale_files"][0]["path"], "tests/conftest.py");
    fs::remove_file(root.join("tests/conftest.py")).unwrap();

    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert False\n").unwrap();
    let stale_test = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(stale_test["valid"], false);
    assert_eq!(stale_test["stale_files"][0]["path"], "tests/test_mod.py");
    fs::remove_file(root.join("tests/test_mod.py")).unwrap();
    let missing_test = gw.call_tool("patch_proof", verify.clone()).unwrap();
    assert_eq!(missing_test["valid"], false);
    assert_eq!(missing_test["stale_files"][0]["reason"], "missing");
    fs::write(root.join("tests/test_mod.py"), "def test_add(): assert True\n").unwrap();

    // Modify file -> proof must become invalid
    fs::write(root.join("src/mod.py"), "def add(a, b):\n    return a + b + 1\n").unwrap();
    let patch_id = proof["patch_id"].as_str().unwrap().to_owned();
    let c2 = gw.call_tool("patch_proof", serde_json::json!({ "action": "verify", "patch_id": patch_id })).unwrap();
    assert_eq!(c2["valid"], false);
    assert_eq!(c2["version_matches"], false);
    assert_eq!(c2["stale_files"][0]["path"], "src/mod.py");
    assert_eq!(c2["stale_files"][0]["reason"], "modified");
    assert!(c2["invalidated_reason"].as_str().unwrap().contains("file_version_changed"));

    // Creating a new proof after editing cannot put the old pass on new bytes.
    let stale_create = gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create", "paths": ["src/mod.py"], "receipt_id": proof["receipt_id"]
            }),
        )
        .unwrap();
    assert_eq!(stale_create["valid"], false);
    assert_eq!(stale_create["file_versions"][0], proof["file_versions"][0]);

    for args in [
        serde_json::json!({ "action": "create", "paths": ["src/mod.py"], "verify_result": res.value["v"] }),
        serde_json::json!({ "action": "verify", "proof": proof }),
        serde_json::json!({ "action": "create", "paths": ["mock_pytest_pp.js"], "receipt_id": proof["receipt_id"] }),
        serde_json::json!({ "action": "verify", "patch_id": "evh_missing" }),
        serde_json::json!({ "action": "create", "paths": ["src/mod.py"], "receipt_id": "evh_missing" }),
    ] {
        assert!(gw.call_tool("patch_proof", args).is_err());
    }

    gw.attach_session(
        harness_types::WorkspaceId::new(workspace_id.clone()),
        harness_types::SessionId::new("other-session"),
    );
    assert!(gw.call_tool("patch_proof", verify).is_err());
    gw.attach_session(harness_types::WorkspaceId::new(workspace_id), harness_types::SessionId::new(session_id));

    fs::write(root.join("mutate_during.txt"), "fixture switch").unwrap();
    let changed = runner
        .exec(
            "proof-changed-during-test",
            r#"
        return await h.verify_targets({targets:["tests/test_mod.py::test_add"],
            require_exact:true, proof_paths:["src/mod.py"]});
    "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(changed.ok, "{:?}", changed.error);
    assert_eq!(changed.value["status"], "incomplete");
    assert_eq!(changed.value["revision"]["state"], "changed");
    assert!(changed.value["revision"].get("receipt_id").is_none());
    assert_eq!(changed.value["revision"]["stale_paths"][0], "src/mod.py");
    assert!(gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create", "paths": ["src/mod.py"]
            })
        )
        .is_err());

    // Outside workspace path must be rejected
    let esc_err = gw
        .call_tool(
            "patch_proof",
            serde_json::json!({
                "action": "create",
                "paths": [outside_file.to_string_lossy().to_string()],
                "receipt_id": proof["receipt_id"]
            }),
        )
        .unwrap_err();
    assert!(
        matches!(
            esc_err,
            ToolsError::PathEscape { .. } | ToolsError::PermissionDenied(_) | ToolsError::InvalidArgument(_)
        ),
        "unexpected error for outside path: {esc_err:?}"
    );
}

#[test]
fn p1b_receipt_facts_flag_off_preserves_byte_for_byte_output_and_on_projects_facts() {
    use harness_tools::{project_tool_result, project_tool_result_with_context};
    use harness_types::HarnessFeatures;

    let features_off = HarnessFeatures::default();
    assert!(!features_off.receipt_facts);

    let bash_raw = serde_json::json!({
        "job_id": "j1",
        "status": "succeeded",
        "exit_code": 0,
        "compressed": false,
        "timed_out": false,
        "cancelled": false,
        "stdout_truncated": false,
        "stderr_truncated": false,
        "stdout_lossy": false,
        "stderr_lossy": false,
        "cleanup_incomplete": false,
        "stdout": "=== 2 passed in 0.05s ===\n",
        "stderr": "",
        "output": "=== 2 passed in 0.05s ===",
        "evidence_handle": "evh_0123456789abcdef01234567"
    });

    // Default (receipt_facts = false): byte-for-byte identical to project_tool_result
    let off_proj = project_tool_result_with_context("bash", &bash_raw, &features_off, None);
    let base_proj = project_tool_result("bash", &bash_raw);
    assert_eq!(serde_json::to_string(off_proj.as_ref()).unwrap(), serde_json::to_string(base_proj.as_ref()).unwrap());
    assert!(off_proj.get("receipt_facts").is_none());

    // Enabled (receipt_facts = true): projects objective receipt_facts without altering exit/status
    let mut features_on = features_off;
    features_on.receipt_facts = true;
    let on_proj = project_tool_result_with_context("bash", &bash_raw, &features_on, None);
    assert_eq!(on_proj["status"], "succeeded");
    assert_eq!(on_proj["exit_code"], 0);
    assert_eq!(on_proj["evidence_handle"], "evh_0123456789abcdef01234567");
    let rf = on_proj.get("receipt_facts").expect("receipt_facts projected");
    assert_eq!(rf["verified_coverage"][0]["counts"]["passed"], 2);
}

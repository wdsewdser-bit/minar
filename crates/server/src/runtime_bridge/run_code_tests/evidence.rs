//! Full outputs behind a handle, receipts and proofs of a script.

use super::*;

// D0: run_code v2 行为范式说明里的每个示例也在真实沙箱和宿主工具上跑一遍，并校验三套 Schema 一致性。
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_run_code_host_evidence_slice_enforces_session_ownership_bounds_and_integrity() {
    let f = Fixture::new();
    let sid_a = f.create();
    let sid_b = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-sess-b-ev",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft
    }));
    let runner_a = SessionToolRunner::new(
        sid_a.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let runner_b = SessionToolRunner::new(
        sid_b.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat,
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_a = runner_a
        .execute(
            CallId::new("ev-a-1"),
            "run_code".into(),
            json!({
                "code": r#"
                    const b = await h.bash(
                        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('汉字边界测试-' + ('Z' * 9000))",
                        { shell: "power_shell" }
                    );
                    // "汉" is 0..3, "字" is 3..6. limit=5 snaps back to 3 ("汉").
                    const utf8Slice = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 5 });
                    const clippedSlice = await h.evidence_slice({ ref: b.output_ref.blake3, offset: 0, limit: 12000 });
                    let oobErr = null;
                    try {
                        await h.evidence_slice({ ref: b.output_ref, offset: 99999, limit: 10 });
                    } catch (e) {
                        oobErr = e.message;
                    }
                    return {
                        hash: b.output_ref.blake3,
                        utf8Text: utf8Slice.text,
                        utf8Len: utf8Slice.len,
                        clipped: clippedSlice.clipped,
                        clippedLen: clippedSlice.len,
                        truncated: clippedSlice.truncated,
                        oobErr,
                    };
                "#,
                "timeout_ms": 30000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_a.is_error, "res_a failed: {}", res_a.output);
    let out_a: Value = serde_json::from_str(&res_a.output).unwrap();
    let val_a = &out_a["value"];
    assert_eq!(val_a["utf8Text"], "汉");
    assert_eq!(val_a["utf8Len"], 3);
    assert_eq!(val_a["clipped"], true);
    assert_eq!(val_a["clippedLen"], 8192);
    assert_eq!(val_a["truncated"], false);
    assert!(val_a["oobErr"].as_str().unwrap().contains("OUT_OF_BOUNDS"));

    let blob_hash = val_a["hash"].as_str().unwrap().to_owned();

    // Session B must be denied with the exact same error as a nonexistent hash
    let res_b = runner_b
        .execute(
            CallId::new("ev-b-1"),
            "run_code".into(),
            json!({
                "code": format!(r#"
                    let cross = null;
                    let missing = null;
                    try {{
                        await h.evidence_slice({{ ref: "{blob_hash}", offset: 0, limit: 32 }});
                    }} catch (e) {{
                        cross = {{ code: e.code, message: e.message }};
                    }}
                    try {{
                        await h.evidence_slice({{ ref: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", offset: 0, limit: 32 }});
                    }} catch (e) {{
                        missing = {{ code: e.code, message: e.message }};
                    }}
                    return {{ cross, missing }};
                "#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_b.is_error, "res_b failed: {}", res_b.output);
    let out_b: Value = serde_json::from_str(&res_b.output).unwrap();
    let val_b = &out_b["value"];
    assert_eq!(val_b["cross"]["code"], "PERMISSION_DENIED");
    assert_eq!(val_b["cross"], val_b["missing"]);
    drop(runner_a);
    drop(runner_b);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn p3_server_targeted_verify_toggle_byte_stability_and_evidence_slice_recovery() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(
        root.join("mock_pytest.js"),
        r#"
console.log("============================= test session starts =============================");
console.log("rootdir: D:\\repo");
console.log("collected 2 items\n");
console.log("tests\\pkg\\test_tv.py::test_fixed PASSED                                 [ 50%]");
console.log("tests\\pkg\\test_tv.py::test_regressed FAILED                              [100%]\n");
console.log("================================== FAILURES ===================================");
console.log("________________________________ test_regressed _______________________________");
console.log("E       AssertionError: regressed");
console.log("tests\\pkg\\test_tv.py:12: AssertionError");
console.log("=========================== short test summary info ===========================");
console.log("FAILED tests\\pkg\\test_tv.py::test_regressed - AssertionError: regressed");
console.log("========================= 1 failed, 1 passed in 0.05s =========================");
process.exit(1);
"#,
    )
    .unwrap();
    if cfg!(windows) {
        std::fs::write(
            root.join("pytest.cmd"),
            "@echo off
node mock_pytest.js %*
",
        )
        .unwrap();
    } else {
        std::fs::write(root.join("pytest"), "#!/bin/sh\nexec node mock_pytest.js \"$@\"\n").unwrap();
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("pytest"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1. Flag off: schema byte-identical & verify_targets rejected
    let off_a = serde_json::to_string(&tool_surface_for_features(&HarnessFeatures::vanilla_classic())).unwrap();
    let mut off_b_feat = HarnessFeatures::vanilla_classic();
    off_b_feat.targeted_verify = false;
    let off_b = serde_json::to_string(&tool_surface_for_features(&off_b_feat)).unwrap();
    assert_eq!(off_a, off_b);

    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.targeted_verify = false;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_off = runner
        .execute(
            CallId::new("p3-srv-off"),
            "verify_targets".into(),
            json!({ "targets": ["tests/pkg/test_tv.py::test_fixed"] }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_off.is_error);
    assert!(res_off.output.contains("CAPABILITY_UNSUPPORTED"));

    let bin = if cfg!(windows) { ".\\pytest.cmd" } else { "./pytest" };

    runner.gateway.lock().unwrap().set_pytest_bin(Some(bin.into()));
    // 2. Flag on: run_code h.verify_targets + h.evidence_slice recovery
    feat.lock().unwrap().targeted_verify = true;
    let res_on = runner
        .execute(
            CallId::new("p3-srv-on"),
            "run_code".into(),
            json!({
                "code": r#"
                    const v = await h.verify_targets({
                        targets: ["tests/pkg/test_tv.py::test_fixed", "tests/pkg/test_tv.py::test_regressed"],
                        baseline_failures: ["tests/pkg/test_tv.py::test_fixed"]
                    });
                    const s = await h.evidence_slice({ ref: v.evidence_ref, offset: 0, limit: 8192 });
                    return { v, sliceText: s.text };
                "#,
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_on.is_error, "res_on failed: {}", res_on.output);
    let out_on: Value = serde_json::from_str(&res_on.output).unwrap();
    let v = &out_on["value"]["v"];
    assert_eq!(v["status"], "failed");
    assert_eq!(v["scope"], "targeted");
    assert_eq!(v["is_full_suite"], false);
    assert_eq!(v["baseline"], "known");
    assert_eq!(v["new_failures"], json!(["tests/pkg/test_tv.py::test_regressed"]));
    assert_eq!(v["baseline_changes"]["turned_green"], json!(["tests/pkg/test_tv.py::test_fixed"]));
    assert!(out_on["value"]["sliceText"].as_str().unwrap().contains("1 failed, 1 passed in 0.05s"));

    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn w11_p3_trace_bundling_and_proof_carrying_patch() {
    use harness_types::features::HarnessFeatures;

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("src/calc.py"), "def div_zero():\n    x = 1\n    return x / 0\n").unwrap();
    std::fs::write(root.join("tests/test_calc.py"), "def test_ok(): pass\n").unwrap();
    std::fs::write(
        root.join("mock_pytest_w11.js"),
        "console.log('============================= test session starts =============================');\nconsole.log('collected 1 item');\nconsole.log('tests/test_calc.py::test_ok PASSED                                        [100%]');\nconsole.log('============================== 1 passed in 0.01s ==============================');\nprocess.exit(0);\n",
    )
    .unwrap();
    let bin = if cfg!(windows) {
        std::fs::write(root.join("pytest_w11.cmd"), "@echo off\r\nnode mock_pytest_w11.js %*\r\n").unwrap();
        ".\\pytest_w11.cmd"
    } else {
        std::fs::write(root.join("pytest_w11.sh"), "#!/bin/sh\nexec node mock_pytest_w11.js \"$@\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.join("pytest_w11.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        "./pytest_w11.sh"
    };

    // 1. Flags off: patch_proof rejected, bash failure has no trace_bundle
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.targeted_verify = false;
        ft.trace_bundling = false;
        ft.proof_carrying_patch = false;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let denied = runner
        .execute(
            CallId::new("p3-pp-off"),
            "patch_proof".into(),
            json!({ "action": "create", "paths": ["src/calc.py"] }),
            CancellationToken::new(),
        )
        .await;
    assert!(denied.is_error);
    assert!(denied.output.contains("CAPABILITY_UNSUPPORTED"));

    let fail_cmd = if cfg!(windows) {
        "echo File \"src/calc.py\", line 3, in div_zero 1>&2 && exit /b 1"
    } else {
        "echo '  File \"src/calc.py\", line 3, in div_zero' >&2; exit 1"
    };
    let bash_off = runner
        .execute(CallId::new("p3-tb-off"), "bash".into(), json!({ "cmd": fail_cmd }), CancellationToken::new())
        .await;
    let bash_off_json: Value = serde_json::from_str(&bash_off.output).unwrap();
    assert!(bash_off_json.get("trace_bundle").is_none());

    runner.gateway.lock().unwrap().set_pytest_bin(Some(bin.into()));
    // 2. Flags on: bash failure includes trace_bundle; run_code verify_targets + patch_proof + invalidation
    {
        let mut guard = feat.lock().unwrap();
        guard.targeted_verify = true;
        guard.trace_bundling = true;
        guard.proof_carrying_patch = true;
    }
    let bash_on = runner
        .execute(CallId::new("p3-tb-on"), "bash".into(), json!({ "cmd": fail_cmd }), CancellationToken::new())
        .await;
    let bash_on_json: Value = serde_json::from_str(&bash_on.output).unwrap();
    let tb = &bash_on_json["trace_bundle"];
    assert_eq!(tb["frames"][0]["path"], "src/calc.py");
    assert_eq!(tb["frames"][0]["line"], 3);
    assert!(tb["evidence_ref"]["blake3"].as_str().is_some());

    let rc = runner
        .execute(
            CallId::new("p3-pp-on"),
            "run_code".into(),
            json!({
                "code": r#"
                    const v = await h.verify_targets({ targets: ["tests/test_calc.py::test_ok"],
                        require_exact: true, proof_paths: ["src/calc.py"] });
                    const p = await h.patch_proof({ action: "create", paths: ["src/calc.py"] });
                    const c1 = await h.patch_proof({ action: "verify", patch_id: p.patch_id });
                    return { p, c1, revision: v.revision };
                "#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!rc.is_error, "run_code failed: {}", rc.output);
    let rc_json: Value = serde_json::from_str(&rc.output).unwrap();
    assert_eq!(rc_json["value"]["revision"]["state"], "bound");
    assert_eq!(rc_json["value"]["revision"]["receipt_id"], rc_json["value"]["p"]["receipt_id"]);
    assert_eq!(rc_json["value"]["p"]["valid"], true, "{}", rc.output);
    assert_eq!(rc_json["value"]["c1"]["valid"], true);
    assert_eq!(rc_json["value"]["c1"]["is_full_suite"], false);

    // Mutate file and verify proof invalidates
    std::fs::write(root.join("src/calc.py"), "def div_zero(): return 1\n").unwrap();
    let patch_id = rc_json["value"]["p"]["patch_id"].as_str().unwrap();
    let c2 = runner
        .execute(
            CallId::new("p3-pp-stale"),
            "patch_proof".into(),
            json!({ "action": "verify", "patch_id": patch_id }),
            CancellationToken::new(),
        )
        .await;
    let c2_json: Value = serde_json::from_str(&c2.output).unwrap();
    assert_eq!(c2_json["valid"], false);
    assert_eq!(c2_json["version_matches"], false);
    assert_eq!(c2_json["stale_files"][0]["path"], "src/calc.py");

    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1a_evidence_slice_classic_ptc_quota_metering_and_raw_failed_bash() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(
        root.join("fail_big.js"),
        r#"
for (let i = 0; i < 400; i++) {
  console.log("line-" + i + "-padding-to-make-output-large-enough-for-quota-and-tail-testing");
}
console.error("FATAL_TAIL_MARKER: assertion failed at bottom");
process.exit(1);
"#,
    )
    .unwrap();

    let mut classic = HarnessFeatures::balanced();
    classic.enable_rationale = false;
    let surface = tool_surface_for_features(&classic);
    let names: Vec<&str> = surface["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"evidence_slice"));

    let feat = Arc::new(Mutex::new(classic));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    // Failed bash keeps stdout/stderr and attaches an evidence handle.
    let fail_off = runner
        .execute(
            CallId::new("p1a-fail-off"),
            "bash".into(),
            json!({ "cmd": "node fail_big.js" }),
            CancellationToken::new(),
        )
        .await;
    let val_off: Value = serde_json::from_str(&fail_off.output).unwrap();
    assert_eq!(val_off["status"], "failed");
    assert!(val_off.get("stdout").is_some());
    assert!(val_off.get("stderr").is_some());
    let handle = val_off["evidence_handle"].as_str().unwrap().to_owned();
    assert!(handle.starts_with("evh_"));
    assert!(val_off.get("evidence_hint").is_none(), "classic mode must not emit an unreachable evidence_hint");

    // In PTC (run_code), h.evidence_slice remains reachable.
    let ptc_fail_off = runner
        .execute(
            CallId::new("p1a-ptc-fail-off"),
            "run_code".into(),
            json!({
                "code": r#"return await h.bash("node fail_big.js");"#,
                "maxChars": 50000,
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!ptc_fail_off.is_error, "ptc_fail_off failed: {}", ptc_fail_off.output);
    let ptc_fail_val: Value = serde_json::from_str(&ptc_fail_off.output).unwrap();
    assert!(ptc_fail_val["value"]["stdout"].as_str().is_some_and(|s| s.contains("line-0-")));
    assert!(ptc_fail_val["value"]["stderr"].as_str().is_some_and(|s| s.contains("FATAL_TAIL_MARKER")));
    assert!(ptc_fail_val["value"]["evidence_handle"].as_str().unwrap().starts_with("evh_"));
    assert!(ptc_fail_val["value"]["evidence_hint"].as_str().unwrap().contains("evidence_slice"));

    // 2. Classic evidence_slice tail read + verify result is NOT re-archived into a new handle
    let classic_tail = runner
        .execute(
            CallId::new("p1a-classic-tail"),
            "evidence_slice".into(),
            json!({ "handle": handle, "anchor": "tail", "limit": 256 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!classic_tail.is_error, "classic_tail failed: {}", classic_tail.output);
    let tail_val: Value = serde_json::from_str(&classic_tail.output).unwrap();
    assert_eq!(tail_val["anchor"], "tail");
    assert_eq!(tail_val["available"], true);
    assert_eq!(tail_val["streams_merged_not_interleaved"], true);
    assert!(tail_val["text"].as_str().unwrap().contains("FATAL_TAIL_MARKER"));
    assert!(tail_val.get("evidence_handle").is_none());
    assert!(tail_val.get("output_ref").is_none());

    // 3. PTC h.evidence_slice shares the same session ledger, quota, and metering (even with ref + handle)
    let ptc_head = runner
        .execute(
            CallId::new("p1a-ptc-head"),
            "run_code".into(),
            json!({
                "code": format!(r#"return await h.evidence_slice({{ handle: "{handle}", anchor: "head", offset: 0, limit: 512 }});"#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!ptc_head.is_error, "ptc_head failed: {}", ptc_head.output);
    let ptc_val: Value = serde_json::from_str(&ptc_head.output).unwrap();
    assert_eq!(ptc_val["value"]["available"], true);
    assert_eq!(ptc_val["value"]["slice_start"], 0);
    assert_eq!(ptc_val["value"]["slice_end"], 512);

    // Check metering recorded both classic (<=256) and PTC (512) reads
    let usage = f.service.usage_get(json!({ "session_id": sid })).unwrap();
    let total_read = usage["evidence_read"]["total_bytes"].as_u64().unwrap();
    assert!(total_read > 512 && total_read <= 256 + 512, "unexpected total_read: {total_read}");
    assert_eq!(usage["evidence_read"]["call_count"], 2);

    // 4. Exhaust per-handle quota (32 KiB = 4 * 8 KiB) across classic + PTC
    for i in 0..4 {
        let r = runner
            .execute(
                CallId::new(format!("p1a-drain-{i}")),
                "evidence_slice".into(),
                json!({ "handle": handle, "anchor": "head", "offset": 0, "limit": 8192 }),
                CancellationToken::new(),
            )
            .await;
        assert!(!r.is_error, "drain {i} failed: {}", r.output);
    }
    let over_quota = runner
        .execute(
            CallId::new("p1a-over-quota"),
            "run_code".into(),
            json!({
                "code": format!(r#"
                    try {{
                        await h.evidence_slice({{ handle: "{handle}", anchor: "head", offset: 0, limit: 64 }});
                        return {{ denied: false }};
                    }} catch (e) {{
                        return {{ denied: true, code: e.code, message: e.message }};
                    }}
                "#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!over_quota.is_error);
    let oq_val: Value = serde_json::from_str(&over_quota.output).unwrap();
    assert_eq!(oq_val["value"]["denied"], true);
    assert_eq!(oq_val["value"]["code"], "PERMISSION_DENIED");
    assert!(oq_val["value"]["message"].as_str().unwrap().contains("QUOTA_EXCEEDED"));

    drop(runner);
    f.shutdown().await;
}

#[tokio::test]
async fn p1b_receipt_facts_default_off_and_cache_prefix_stable() {
    use harness_types::features::tool_surface_for_features;
    use harness_types::{FeaturePreset, HarnessFeatures, HarnessFeaturesPatch, ToolSurfaceMode};

    // 1. All presets keep receipt_facts off by default
    assert!(!HarnessFeatures::default().receipt_facts);
    assert!(!HarnessFeatures::ultra_saver().receipt_facts);
    assert!(!HarnessFeatures::balanced().receipt_facts);
    assert!(!HarnessFeatures::vanilla_classic().receipt_facts);
    assert!(!HarnessFeatures::from_preset(FeaturePreset::Balanced).receipt_facts);

    // 2. Enabling receipt_facts only appends a field note to the run_code description;
    //    every other tool definition stays byte-identical (the note is what lets the model use the field).
    let mut off = HarnessFeatures::default();
    let mut on = off.clone();
    on.apply_patch(&HarnessFeaturesPatch { receipt_facts: Some(true), ..Default::default() });
    assert!(on.receipt_facts);
    let same_but_run_code_note = |off: &HarnessFeatures, on: &HarnessFeatures| {
        let a = tool_surface_for_features(off);
        let mut b = tool_surface_for_features(on);
        for (ta, tb) in a["tools"].as_array().unwrap().iter().zip(b["tools"].as_array_mut().unwrap().iter_mut()) {
            if ta["name"] == "run_code" {
                let (da, db) = (ta["description"].as_str().unwrap(), tb["description"].as_str().unwrap());
                assert!(db.starts_with(da) && db.contains("receipt_facts"));
                tb["description"] = ta["description"].clone();
            }
        }
        assert_eq!(a, b);
    };
    same_but_run_code_note(&off, &on);

    off.tool_surface_mode = ToolSurfaceMode::ClassicTools;
    on.tool_surface_mode = ToolSurfaceMode::ClassicTools;
    same_but_run_code_note(&off, &on);
}

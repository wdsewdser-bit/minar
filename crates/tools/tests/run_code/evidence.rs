//! Reading what was cut from a result.

use std::fs;

use harness_store::{Store, StoreConfig};
use harness_tools::{RunCodeConfig, RunCodeRunner, ToolGateway};
use harness_types::HarnessFeatures;

use super::support::new_gateway_harness;

#[test]
fn evidence_slice_in_run_code_covers_range_bounds_clip_acl_corruption_truncation_and_utf8() {
    use harness_tools::{BashOptions, BashShell};

    let (dir, _ws_path, mut gw_a) = new_gateway_harness();
    let store = Store::open({
        let mut cfg = StoreConfig::new(dir.path().join("data"));
        cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        cfg
    })
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    // 1. Run bash in Session A producing multi-byte UTF-8 output and test exact range + UTF-8 boundary + BlobRef / blake3 string
    let r1 = runner
        .exec(
            "ev-slice-1",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const fullByObj = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 100 });
                // "alpha-" is 6 bytes, the two Chinese characters take 3 bytes each. limit: 8 from offset 0 lands inside the first,
                // so it snaps to 6 ("alpha-").
                const s1 = await h.evidence_slice({ ref: b.output_ref.blake3, offset: 0, limit: 8 });
                const s2 = await h.evidence_slice({ ref: s1.ref, offset: s1.offset + s1.len, limit: 7 });
                const s3 = await h.evidence_slice({ ref: s1.ref, offset: s2.offset + s2.len, limit: 100 });
                let oobCode = null;
                let oobMsg = null;
                try {
                    await h.evidence_slice({ ref: b.output_ref, offset: fullByObj.total_len, limit: 10 });
                } catch (e) {
                    oobCode = e.code;
                    oobMsg = e.message;
                }
                return { ref: b.output_ref, fullByObj, s1, s2, s3, oobCode, oobMsg };
            "#
            .replace("__BASH_FIXTURE__", if cfg!(windows) { "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('alpha-你好世界-omega')" } else { "printf '%s' 'alpha-你好世界-omega'" })
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r1.ok, "ev-slice-1 failed: {:?}", r1.error);
    assert_eq!(r1.value["fullByObj"]["text"], "alpha-你好世界-omega");
    assert_eq!(r1.value["fullByObj"]["eof"], true);
    assert_eq!(r1.value["fullByObj"]["truncated"], false);
    assert_eq!(r1.value["fullByObj"]["clipped"], false);
    assert_eq!(r1.value["fullByObj"]["content_type"], "text/plain; charset=utf-8");
    assert_eq!(r1.value["s1"]["text"], "alpha-");
    assert_eq!(r1.value["s1"]["len"], 6);
    assert_eq!(r1.value["s1"]["eof"], false);
    assert_eq!(r1.value["s2"]["text"], "你好");
    assert_eq!(r1.value["s2"]["offset"], 6);
    assert_eq!(r1.value["s2"]["len"], 6);
    assert_eq!(r1.value["s3"]["text"], "世界-omega");
    assert_eq!(r1.value["s3"]["eof"], true);
    assert_eq!(r1.value["oobCode"], "INVALID_ARGUMENT");
    assert!(r1.value["oobMsg"].as_str().unwrap().contains("OUT_OF_BOUNDS"));

    let sess_a_blob_hash = r1.value["ref"]["blake3"].as_str().unwrap().to_owned();

    // 2. Truncated bash capture (max_capture_bytes = 24) -> truncated: true in evidence_slice
    let trunc_bash = gw_a
        .bash(
            "echo 0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
            BashOptions { shell: BashShell::Auto, max_capture_bytes: Some(24), ..BashOptions::default() },
        )
        .unwrap();
    assert!(trunc_bash.stdout_truncated);
    let trunc_ref = trunc_bash.output_ref.unwrap();
    let r_trunc = runner
        .exec(
            "ev-slice-trunc",
            &format!(r#"return await h.evidence_slice({{ ref: "{}", offset: 0, limit: 64 }});"#, trunc_ref.blake3),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_trunc.ok, "ev-slice-trunc failed: {:?}", r_trunc.error);
    assert_eq!(r_trunc.value["truncated"], true);

    // 3. Cross-session isolation: Session B cannot read Session A's evidence ref, and error doesn't leak existence
    let ws_b = dir.path().join("workspace_b");
    fs::create_dir_all(&ws_b).unwrap();
    let mut gw_b = ToolGateway::new(&ws_b, store.clone(), HarnessFeatures::ultra_saver());
    gw_b.bootstrap_session().unwrap();
    let r_cross = runner
        .exec(
            "ev-slice-cross",
            &format!(
                r#"
                    let crossErr = null;
                    let missingErr = null;
                    try {{
                        await h.evidence_slice({{ ref: "{sess_a_blob_hash}", offset: 0, limit: 16 }});
                    }} catch (e) {{
                        crossErr = {{ code: e.code, message: e.message }};
                    }}
                    try {{
                        await h.evidence_slice({{ ref: "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", offset: 0, limit: 16 }});
                    }} catch (e) {{
                        missingErr = {{ code: e.code, message: e.message }};
                    }}
                    return {{ crossErr, missingErr }};
                "#
            ),
            Some(5000),
            None,
            &mut gw_b,
        )
        .unwrap();
    assert!(r_cross.ok);
    assert_eq!(r_cross.value["crossErr"]["code"], "PERMISSION_DENIED");
    assert_eq!(
        r_cross.value["crossErr"], r_cross.value["missingErr"],
        "cross-session rejection must not leak whether the blob exists"
    );

    // 4. Limit > 8192 clipped to 8192 (clipped: true) and disk blob corruption / deletion error
    let r_big = runner
        .exec(
            "ev-slice-big",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const s = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 16384 });
                return { ref: b.output_ref, slice: s };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) { "[Console]::Write('X' * 40000)" } else { "printf '%040000d' 0 | tr '0' X" },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_big.ok, "ev-slice-big failed: {:?}", r_big.error);
    assert_eq!(r_big.value["slice"]["clipped"], true);
    assert_eq!(r_big.value["slice"]["len"], 8192);
    assert_eq!(r_big.value["slice"]["total_len"], 40000);
    assert_eq!(r_big.value["slice"]["eof"], false);

    let big_hash = r_big.value["ref"]["blake3"].as_str().unwrap().to_owned();
    let blob_file = dir.path().join("data").join("blobs").join(&big_hash);
    assert!(blob_file.exists());
    fs::write(&blob_file, "Y".repeat(40000)).unwrap();

    let r_corrupt = runner
        .exec(
            "ev-slice-corrupt",
            &format!(
                r#"
                    try {{
                        await h.evidence_slice({{ ref: "{big_hash}", offset: 0, limit: 64 }});
                        return {{ failed: false }};
                    }} catch (e) {{
                        return {{ failed: true, code: e.code, message: e.message }};
                    }}
                "#
            ),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_corrupt.ok);
    assert_eq!(r_corrupt.value["failed"], true);
    assert!(r_corrupt.value["message"].as_str().unwrap().contains("EVIDENCE_BLOB_CORRUPTED"));

    fs::remove_file(&blob_file).unwrap();
    let r_deleted = runner
        .exec(
            "ev-slice-deleted",
            &format!(
                r#"
                    try {{
                        await h.evidence_slice({{ ref: "{big_hash}", offset: 0, limit: 64 }});
                        return {{ failed: false }};
                    }} catch (e) {{
                        return {{ failed: true, code: e.code, message: e.message }};
                    }}
                "#
            ),
            Some(5000),
            None,
            &mut gw_a,
        )
        .unwrap();
    assert!(r_deleted.ok);
    assert_eq!(r_deleted.value["failed"], true);
    assert!(r_deleted.value["message"].as_str().unwrap().contains("EVIDENCE_BLOB_MISSING"));
}

#[test]
fn p1a_evidence_handle_tail_utf8_bare_blake3_rejected_fail_open_in_run_code() {
    let (dir, ws_path, mut gw) = new_gateway_harness();
    fs::write(
        ws_path.join("p1a_fail.js"),
        "console.log('out'); console.error('TAIL_FAIL'); process.exit(1);
",
    )
    .unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let r1 = runner
        .exec(
            "p1a-rc-1",
            &r#"
                const b = await h.bash(
                    "__BASH_FIXTURE__",
                    { shell: "__BASH_SHELL__" }
                );
                const tail = await h.evidence_slice({ handle: b.evidence_handle, anchor: "tail", limit: 6 });
                const head = await h.evidence_slice({ handle: b.evidence_handle, anchor: "head", offset: 0, limit: 8 });
                let bareCode = null;
                try {
                    await h.evidence_slice({ handle: b.output_ref.blake3, offset: 0, limit: 10 });
                } catch (e) {
                    bareCode = e.code;
                }
                return { ref: b.output_ref, handle: b.evidence_handle, tail, head, bareCode };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) {
                    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('alpha-你好世界-omega')"
                } else {
                    "printf '%s' 'alpha-你好世界-omega'"
                },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r1.ok, "p1a-rc-1 failed: {:?}", r1.error);
    assert!(r1.value["handle"].as_str().unwrap().starts_with("evh_"));
    assert_eq!(r1.value["tail"]["anchor"], "tail");
    assert_eq!(r1.value["tail"]["text"], "-omega");
    assert_eq!(r1.value["tail"]["has_more"], true);
    assert_eq!(r1.value["head"]["text"], "alpha-");
    assert_eq!(r1.value["head"]["slice_end"], 6);
    assert_eq!(r1.value["bareCode"], "INVALID_ARGUMENT");

    // Failed bash keeps stdout/stderr and attaches an evidence handle and hint.
    let r_fail_off =
        runner.exec("p1a-fail-off", r#"return await h.bash("node p1a_fail.js");"#, Some(10000), None, &mut gw).unwrap();
    assert!(r_fail_off.ok);
    assert_eq!(r_fail_off.value["status"], "failed");
    assert!(r_fail_off.value["evidence_handle"].as_str().unwrap().starts_with("evh_"));
    assert!(r_fail_off.value["evidence_hint"].as_str().unwrap().contains("evidence_slice"));
    assert!(r_fail_off.value.get("stdout").is_some());
    assert!(r_fail_off.value.get("stderr").is_some());

    let r_fail_with_tail = runner
        .exec(
            "p1a-fail-with-tail",
            r#"
                const b = await h.bash("node p1a_fail.js");
                const t = await h.evidence_slice({ handle: b.evidence_handle, anchor: "tail", limit: 64 });
                return { b, t, stdoutLen: b.stdout.length, stderrLen: b.stderr.length };
            "#,
            Some(10000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_fail_with_tail.ok);
    assert!(r_fail_with_tail.value["b"].get("stdout").is_some());
    assert!(r_fail_with_tail.value["b"].get("stderr").is_some());
    assert!(r_fail_with_tail.value["stdoutLen"].as_u64().unwrap() > 0);
    assert!(r_fail_with_tail.value["stderrLen"].as_u64().unwrap() > 0);
    assert!(r_fail_with_tail.value["t"]["text"].as_str().unwrap().contains("TAIL_FAIL"));
    assert_eq!(r_fail_with_tail.value["t"]["streams_merged_not_interleaved"], true);
    // Big blob missing -> fail-open EVIDENCE_UNAVAILABLE
    let r_big = runner
        .exec(
            "p1a-big-missing",
            &r#"
                const b = await h.bash("__BASH_FIXTURE__", { shell: "__BASH_SHELL__" });
                return { hash: b.output_ref.blake3, handle: b.evidence_handle };
            "#
            .replace(
                "__BASH_FIXTURE__",
                if cfg!(windows) { "[Console]::Write('Z' * 40000)" } else { "printf '%040000d' 0 | tr '0' Z" },
            )
            .replace("__BASH_SHELL__", if cfg!(windows) { "power_shell" } else { "auto" }),
            Some(15000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_big.ok);
    let blob_file = dir.path().join("data").join("blobs").join(r_big.value["hash"].as_str().unwrap());
    fs::remove_file(&blob_file).unwrap();
    let r_miss = runner
        .exec(
            "p1a-miss-check",
            &format!(
                r#"return await h.evidence_slice({{ handle: "{}", anchor: "tail", limit: 64 }});"#,
                r_big.value["handle"].as_str().unwrap()
            ),
            Some(5000),
            None,
            &mut gw,
        )
        .unwrap();
    assert!(r_miss.ok);
    assert_eq!(r_miss.value["available"], false);
    assert_eq!(r_miss.value["has_more"], false);
    assert_eq!(r_miss.value["error_code"], "EVIDENCE_UNAVAILABLE");
}

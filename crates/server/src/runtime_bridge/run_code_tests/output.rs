//! What the model reads of a script that ran.

use super::*;

// Every example in the run_code description runs against the real sandbox and host helpers.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_description_examples_execute_against_real_helpers() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/util.mjs"), "export function a() {}\nexport async function b() {}\n").unwrap();
    std::fs::write(root.join("src/config.py"), "timeout = 30\n").unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_config.py"), "assert timeout == 30\n").unwrap();
    std::fs::write(root.join("TODO.md"), "the next task\n").unwrap();
    // Stands in for pytest: one test has always failed, the other one fails if only one of the files is edited.
    let pytest = r#"import { readFileSync } from "node:fs";
const number = (path) => readFileSync(path, "utf8").match(/\d+/)[0];
console.log("FAILED tests/test_old.py::test_old - AssertionError");
if (number("src/config.py") !== number("tests/test_config.py")) console.log("FAILED tests/test_config.py::test_timeout");
process.exit(1);
"#;
    std::fs::write(root.join("pytest.mjs"), pytest).unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new({
            let mut feat = HarnessFeatures::ultra_saver();
            feat.enable_rationale = false;
            feat
        })),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let desc = harness_types::features::RUN_CODE_DESCRIPTION;
    let mut blocks: Vec<&str> = desc.split("```js\n").skip(1).map(|b| b.split("\n```").next().unwrap()).collect();
    assert_eq!(blocks.len(), 2, "description examples changed; update this test");
    blocks.push(
        "await h.edit('tests/test_config.py', [{ old: '== 60', new: '== 70' }]);
        console.log(await load('finish')(() => 'the next task'));",
    );
    let expect = ["2: export async function b() {}", "the next task", "FAILED tests/test_config.py::test_timeout"];
    for (i, code) in blocks.iter().enumerate() {
        let res = runner
            .execute(
                CallId::new(format!("example-{i}")),
                "run_code".into(),
                json!({"code": code.replace("pytest -q", "node pytest.mjs"), "timeout_ms": 60000}),
                CancellationToken::new(),
            )
            .await;
        assert!(!res.is_error, "example {} failed: {}", i + 1, res.output);
        assert!(res.output.contains(expect[i]), "example {} output: {}", i + 1, res.output);
        assert_eq!(res.output.contains("the next task"), i == 1, "a new failure stops it: {}", res.output);
    }
    assert!(std::fs::read_to_string(root.join("src/config.py")).unwrap().contains("timeout = 60"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_h_bash_carries_js_additive_fields() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("fail.js"), "console.log('collected 1 items');console.log('FAILED tests/t.py::test_x - AssertionError');console.log('==== 1 failed in 0.01s ====');process.exit(1);").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.trace_bundling = true;
        ft.receipt_facts = true;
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
    let res = runner
        .execute(
            CallId::new("rc-additive"),
            "run_code".into(),
            json!({ "code": "const r = await h.bash('node fail.js'); return Object.keys(r).sort().join(',');", "timeout_ms": 15000 }),
            CancellationToken::new(),
        )
        .await;
    eprintln!("RUN_CODE_KEYS_OUTPUT={}", res.output);
    assert!(res.output.contains("receipt_facts"), "receipt_facts missing: {}", res.output);
}

async fn run_code_logs_case(code: &str, call: &str) -> (String, Vec<Value>) {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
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
    let res = runner
        .execute(
            CallId::new(call),
            "run_code".into(),
            json!({ "code": code, "timeout_ms": 15000 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "{call} failed: {}", res.output);
    let states: Vec<Value> = f
        .events(&sid, "tool.state")
        .into_iter()
        .filter(|p| p["call_id"] == call && p["state"] == "completed")
        .collect();
    f.shutdown().await;
    (res.output, states)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_dropped_logs_reach_model_output() {
    let (out, states) = run_code_logs_case(
        "console.log('x'.repeat(256 * 1024 + 1)); console.error('TAIL_ERROR'); return 1;",
        "rc-logs-dropped",
    )
    .await;
    assert!(
        out.contains("[logs truncated: 1 console calls dropped, including 1 console.error]"),
        "truncation notice missing: {}",
        &out[out.len().saturating_sub(400)..]
    );
    // tool.state must carry the drop counters too.
    assert_eq!(states.len(), 1, "expected one completed tool.state: {states:?}");
    assert_eq!(states[0]["logs_truncated"], true, "{:?}", states[0]);
    assert_eq!(states[0]["dropped_log_calls"], 1);
    assert_eq!(states[0]["dropped_error_calls"], 1);
    let (clean, clean_states) =
        run_code_logs_case("console.log('a'); console.error('b'); return 1;", "rc-logs-clean").await;
    assert!(!clean.contains("logs truncated"), "unexpected notice: {clean}");
    assert_eq!(clean_states.len(), 1, "expected one completed tool.state: {clean_states:?}");
    assert!(clean_states[0].get("logs_truncated").is_none(), "{:?}", clean_states[0]);
}

#[harness_fixture_test::test(flavor = "multi_thread")]
async fn run_code_output_over_cap_is_clipped_and_pageable_without_read_quota() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let mut ft = HarnessFeatures::ultra_saver();
    ft.enable_rationale = false;
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new(ft)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let code = "console.log('HEAD'); for (let i = 0; i < 400; i++) console.log('汉字行-' + i + '汉'.repeat(100)); console.log('TAIL');";
    let res = runner
        .execute(CallId::new("cap-1"), "run_code".into(), json!({ "code": code }), CancellationToken::new())
        .await;
    assert!(!res.is_error, "{}", res.output);
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(val["output_truncated"], true);
    let text = val["output"].as_str().unwrap();
    assert!(text.starts_with("HEAD") && text.trim_end().ends_with("TAIL"), "{text}");
    assert!((12_000..16_600).contains(&text.chars().count()), "{}", text.chars().count());
    let handle = text.split("handle: \"").nth(1).unwrap().split('"').next().unwrap();

    // Read back far past the 64KB session quota.
    let page = format!(
        "let offset = 0, pages = 0, size = 0; for (;;) {{ const r = await h.evidence_slice({{ handle: '{handle}', offset, limit: 8192 }}); pages++; size = r.captured_bytes; if (!r.has_more) break; offset = r.next_offset; }} for (let i = 0; i < 4; i++) {{ for (let o = 0; o < size - 8192; o += 8192) await h.evidence_slice({{ handle: '{handle}', offset: 0, limit: 8192 }}); }} return {{ pages, size }};"
    );
    let res = runner
        .execute(CallId::new("cap-2"), "run_code".into(), json!({ "code": page }), CancellationToken::new())
        .await;
    assert!(!res.is_error, "{}", res.output);
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert!(val["value"]["size"].as_u64().unwrap() > 40_000, "{val}");

    // Paging must not consume the ordinary evidence quota.
    let res = runner
        .execute(
            CallId::new("cap-ref"),
            "run_code".into(),
            json!({ "code": r#"const b = await h.bash("node -e \"console.log('z'.repeat(20000))\""); const a = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 100 }); const c = await h.evidence_slice({ handle: b.evidence_handle, offset: 0, limit: 100 }); return a.text.length + c.text.length;"# }),
            CancellationToken::new(),
        )
        .await;
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(val["value"], 200, "{}", res.output);

    // A larger maxChars leaves output intact.
    let res = runner
        .execute(
            CallId::new("cap-3"),
            "run_code".into(),
            json!({ "code": "console.log('x'.repeat(20000));", "maxChars": 50000 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.output.contains("output_truncated"), "{}", res.output.len());

    // The failure path is capped too.
    let res = runner
        .execute(
            CallId::new("cap-4"),
            "run_code".into(),
            json!({ "code": "console.log('y'.repeat(20000)); throw new Error('boom');" }),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_error && res.output.contains("output_truncated") && res.output.contains("boom"));
    assert!(res.output.len() < 18_000, "{}", res.output.len());
}

use super::*;
use crate::runtime_bridge::test_support::Fixture;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_run_code_results_read_as_text_and_keep_problems() {
    use crate::runtime_bridge::{tool_images::mcp_content, *};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let run = async |id: &str, code: &str| {
        runner
            .execute(
                CallId::new(id),
                "run_code".into(),
                json!({
                    "code": code, "rationale": "Exercise the model view of a finished script."
                }),
                CancellationToken::new(),
            )
            .await
    };
    let text = |res: &ToolExecResult| harness_tools::run_code_model_text(&res.output);

    let res = run("plain", "console.log('a \"b\"'); console.log('c');").await;
    assert_eq!(text(&res).unwrap(), "a \"b\"\nc");
    assert!(serde_json::from_str::<Value>(&res.output).is_ok(), "stored result keeps the envelope");

    let code = if cfg!(windows) {
        "await h.bash('exit 3', {shell:'power_shell'}); console.log('after');"
    } else {
        "await h.bash('exit 3', {shell:'sh'}); console.log('after');"
    };
    let view = text(&run("exit", code).await).unwrap();
    assert!(view.starts_with("after\n[run_code] WARNING:") && view.ends_with("exit 3"), "{view}");

    let res = run("throw", "console.log('before'); throw new Error('boom');").await;
    assert!(res.is_error && serde_json::from_str::<Value>(&res.output).is_ok(), "{}", res.output);
    assert_eq!(text(&res).unwrap(), "before\n[run_code] failed: Error: boom\n    at run_code.mjs:1:30");

    let res = run("big", "console.log('x\\n'.repeat(9000));").await;
    let view = text(&res).unwrap();
    assert!(view.contains("[output truncated:") && view.ends_with("[run_code] output_truncated: true"), "{view}");

    let mut res = run("image", "console.log('shot');").await;
    res.images.push(harness_types::ToolImage {
        blob: f.service.store.put_blob(b"png", "image/png").unwrap(),
        path: "a.png".into(),
        width: 1,
        height: 1,
        drawn: None,
    });
    let content = mcp_content(Some(&f.service.store), &res, false).unwrap();
    let view = harness_tools::run_code_model_text(content[0]["text"].as_str().unwrap()).unwrap();
    assert!(view.starts_with("shot\n") && view.contains("a.png"), "{view}");
    f.shutdown().await;
}

#[test]
fn h_summary_tracker_counts_errors_flags_overlaps_and_bytes() {
    let mut tracker = HSummaryTracker::default();

    // 1) h.read [1..10] rev1
    let m1 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 1, "end": 10 }));
    let r1 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 1, "end_line": 10 });
    tracker.record_call("read", &m1, Ok(&r1));

    // 2) h.read [5..15] rev1 -> overlaps [1..10]
    let m2 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 5, "end": 15 }));
    let r2 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 5, "end_line": 15 });
    tracker.record_call("read", &m2, Ok(&r2));

    // 3) h.read [16..20] rev1 -> disjoint
    let m3 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 16, "end": 20 }));
    let r3 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 16, "end_line": 20 });
    tracker.record_call("read", &m3, Ok(&r3));

    // 4) h.read [1..10] rev2 -> different version, not an overlap
    let m4 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 1, "end": 10 }));
    let r4 = json!({ "path": "a.rs", "rev_short": "rev2", "start_line": 1, "end_line": 10 });
    tracker.record_call("read", &m4, Ok(&r4));

    // 5) h.read outline_only -> should not count as overlap
    let m5 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "outline_only": true }));
    let r5 = json!({ "path": "a.rs", "rev_short": "rev2", "start_line": 1, "end_line": 20 });
    tracker.record_call("read", &m5, Ok(&r5));

    // 6) h.read whole file on b.rs
    let m6 = HSummaryTracker::extract_meta("read", &json!({ "path": "b.rs" }));
    let r6 = json!({ "path": "b.rs", "rev_short": "revb", "start_line": 1, "end_line": 5 });
    tracker.record_call("read", &m6, Ok(&r6));

    // 7) h.grep with context_lines + rev_short/before/after in result
    let mg = HSummaryTracker::extract_meta("grep", &json!({ "pattern": "fn", "context_lines": 2 }));
    let rg = json!({
        "matches": [{
            "path": "a.rs",
            "line": 3,
            "text": "fn main() {}",
            "rev_short": "rev1",
            "before": [{ "line": 2, "text": "//" }],
            "after": [{ "line": 4, "text": "}" }]
        }]
    });
    tracker.record_call("grep", &mg, Ok(&rg));

    // 8) h.edit multi-hunk + expected_rev + object overload
    let me = HSummaryTracker::extract_meta(
        "edit",
        &json!({
            "path": "a.rs",
            "edits": [{ "start": 1, "end": 1 }, { "start": 5, "end": 5 }],
            "expected_rev": "rev1",
            "_object_overload": true
        }),
    );
    let re = json!({ "path": "a.rs", "after_rev_short": "rev2" });
    tracker.record_call("edit", &me, Ok(&re));

    // 9) h.write CAS ok
    let mw1 =
        HSummaryTracker::extract_meta("write", &json!({ "path": "c.rs", "content": "x", "expected_rev": "rev0" }));
    tracker.record_call("write", &mw1, Ok(&json!({ "path": "c.rs" })));

    // 10) h.write error (simulating caught JS error)
    let mw2 = HSummaryTracker::extract_meta("write", &json!({ "path": "c.rs", "content": "x", "force": true }));
    let err = ToolsError::PermissionDenied("PERMISSION_DENIED: denied".to_owned());
    tracker.record_call("write", &mw2, Err(&err));

    let logs = vec!["hello".to_owned(), "世界".to_owned()];
    let val = json!({ "ok": 1 });
    let summary = tracker.finish(&logs, Some(&val));

    assert_eq!(summary.total_calls, 10);
    assert_eq!(summary.by_tool.get("read"), Some(&6));
    assert_eq!(summary.by_tool.get("grep"), Some(&1));
    assert_eq!(summary.by_tool.get("edit"), Some(&1));
    assert_eq!(summary.by_tool.get("write"), Some(&2));
    assert_eq!(summary.error_count, 1);
    assert_eq!(summary.error_codes.get("PERMISSION_DENIED"), Some(&1));

    assert_eq!(summary.read.calls, 6);
    assert_eq!(summary.read.ranged_calls, 4);
    assert_eq!(summary.read.whole_file_calls, 1);
    assert_eq!(summary.read.outline_calls, 1);
    assert_eq!(summary.read.overlap_calls, 1);
    assert_eq!(summary.read.total_lines_read, 10 + 11 + 5 + 10 + 5);

    assert_eq!(summary.grep.calls, 1);
    assert_eq!(summary.grep.context_lines_calls, 1);
    assert_eq!(summary.grep.rev_short_calls, 1);
    assert_eq!(summary.grep.before_calls, 1);
    assert_eq!(summary.grep.after_calls, 1);

    assert_eq!(summary.edit.calls, 1);
    assert_eq!(summary.edit.multi_hunk_calls, 1);
    assert_eq!(summary.edit.total_hunks, 2);
    assert_eq!(summary.edit.expected_rev_calls, 1);
    assert_eq!(summary.edit.object_overload_calls, 1);

    assert_eq!(summary.write.calls, 2);
    assert_eq!(summary.write.cas_calls, 1);
    assert_eq!(summary.write.force_calls, 1);

    assert_eq!(summary.logs_bytes, 11);
    assert_eq!(summary.value_bytes, 8);

    let serialized = serde_json::to_string(&summary).unwrap();
    assert!(!serialized.contains("a.rs"));
    assert!(!serialized.contains("b.rs"));
    assert!(!serialized.contains("c.rs"));
}

#[test]
fn output_cap_includes_large_diagnostics_and_json_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let raw = json!({"ok":false, "diagnostics": format!("START{}END", "\n\t".repeat(40_000))});
    let capped = cap_model_output(&store, "session", raw.to_string(), 1000);
    assert!(capped.chars().count() <= 1000);
    let val: Value = serde_json::from_str(&capped).unwrap();
    assert_eq!(val["ok"], false);
    assert_eq!(val["output_truncated"], true);
    assert!(capped.contains("START") && capped.contains("END"));
}

#[test]
fn output_cap_counts_the_text_that_the_model_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    // Each line is 4 characters of text and 8 of JSON.
    let result = |lines: usize| {
        let receipt = json!({"steps": vec![json!({"h_call":1,"status":"succeeded","tool":"bash"}); 40]});
        json!({"ok":true, "logs":["\"\\\t\n".repeat(lines)], "value":null, "receipt":receipt}).to_string()
    };
    let fits = result(240);
    assert!(fits.chars().count() > 2000);
    assert_eq!(cap_model_output(&store, "session", fits.clone(), 1000), fits);

    let capped = cap_model_output(&store, "session", result(400), 1000);
    let shown = harness_tools::run_code_model_text(&capped).unwrap();
    assert!(
        shown.contains("[output truncated: 1600 chars") && (700..=1000).contains(&shown.chars().count()),
        "{shown}"
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_many_records_ordered_reads_in_a_readonly_session() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("a"), "one\ntwo\n").unwrap();
    std::fs::write(root.join("b"), "other\n").unwrap();
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("deny_unapproved".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.readonly_tool_access = Some(false);
    let code = r#"
            const rows = await h.read_many(['b',{path:'a',start:2,end:2}]);
            return rows.map(r=>r.content);
        "#;
    let res = runner
        .execute(
            CallId::new("rc-many"),
            "run_code".into(),
            json!({
                "code": code, "rationale": "Read two independent excerpts without changing files."
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "{}", res.output);
    let result: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(result["value"], json!(["other\n", "two\n"]));
    let events = f.events(&sid, "tool.state");
    let event = events.iter().find(|e| e["call_id"] == "rc-many" && e["state"] == "completed").unwrap();
    assert_eq!(event["h_summary"]["by_tool"]["read"], 2);
    assert_eq!(event["h_summary"]["read"]["ranged_calls"], 1);
    assert_eq!(res.applied_file_changes, 0);
    assert_eq!(res.hot_files.len(), 2);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn h_summary_e2e_ipc_attaches_to_tool_state_without_changing_model_output() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let lines: String = (1..=20)
        .map(|i| {
            format!(
                "line_{i}
"
            )
        })
        .collect();
    std::fs::write(root.join("sample.txt"), &lines).unwrap();

    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures {
            compact_edit_ack: true,
            object_object_hint: true,
            ..HarnessFeatures::ultra_saver()
        })),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let code = r#"
            const r1 = await h.read("sample.txt", { start: 1, end: 5 });
            const r2 = await h.read("sample.txt", { start: 3, end: 8 });
            const g = await h.grep("line_10", { context_lines: 1 });
            const ed = await h.edit({
                path: "sample.txt",
                edits: [
                    { start: 1, end: 1, old_anchor: "line_1", new_text: "LINE_1" },
                    { start: 2, end: 2, old_anchor: "line_2", new_text: "LINE_2" },
                ],
                expected_rev: r1.rev_short,
            });
            let caught = null;
            try {
                await h.write("sample.txt", "overwrite", { expected_rev: "00000000" });
            } catch (e) {
                caught = e.code;
            }
            console.log("log_entry");
            return { ed_ok: !!ed.after_rev_short, caught, g_count: g.matches.length };
        "#;

    let res = runner
        .execute(
            CallId::new("rc-e2e-ok"),
            "run_code".into(),
            json!({ "code": code, "rationale": "Execute read/grep/edit/write CAS batch for h_summary verification." }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "expected ok, got: {}", res.output);
    assert!(!res.output.contains("h_summary"), "model output must not contain h_summary");
    assert!(!res.output.contains("_object_overload"));

    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["value"], json!({ "ed_ok": true, "caught": "STALE_REVISION", "g_count": 1 }));
    assert_eq!(parsed["logs"], json!(["log_entry"]));
    assert!(parsed["applied_changes"].as_array().is_some_and(|a| a.len() == 1));

    let states = f.events(&sid, "tool.state");
    let completed = states
        .iter()
        .find(|e| e["call_id"] == "rc-e2e-ok" && e["state"] == "completed")
        .expect("completed tool.state event");
    let hs = &completed["h_summary"];
    assert_eq!(hs["total_calls"], 5);
    assert_eq!(hs["by_tool"]["read"], 2);
    assert_eq!(hs["by_tool"]["grep"], 1);
    assert_eq!(hs["by_tool"]["edit"], 1);
    assert_eq!(hs["by_tool"]["write"], 1);
    assert_eq!(hs["error_count"], 1);
    assert_eq!(hs["error_codes"]["STALE_REVISION"], 1);
    assert_eq!(hs["read"]["ranged_calls"], 2);
    assert_eq!(hs["read"]["overlap_calls"], 1);
    assert_eq!(hs["grep"]["context_lines_calls"], 1);
    assert_eq!(hs["grep"]["rev_short_calls"], 1);
    assert_eq!(hs["grep"]["before_calls"], 1);
    assert_eq!(hs["grep"]["after_calls"], 1);
    assert_eq!(hs["edit"]["multi_hunk_calls"], 1);
    assert_eq!(hs["edit"]["total_hunks"], 2);
    assert_eq!(hs["edit"]["expected_rev_calls"], 1);
    assert_eq!(hs["edit"]["object_overload_calls"], 1);
    assert_eq!(hs["write"]["cas_calls"], 1);
    assert_eq!(hs["logs_bytes"], "log_entry".len());
    assert_eq!(hs["value_bytes"], serde_json::to_string(&parsed["value"]).unwrap().len());

    // Also verify failed run_code + >16k output truncation independence
    let big_code = r#"
            await h.read("sample.txt", { start: 1, end: 2 });
            return "x".repeat(20000);
        "#;
    let big_res = runner
        .execute(
            CallId::new("rc-e2e-big"),
            "run_code".into(),
            json!({ "code": big_code, "rationale": "Verify output truncation keeps h_summary intact." }),
            CancellationToken::new(),
        )
        .await;
    assert!(!big_res.is_error);
    let big_ev = f
        .events(&sid, "tool.state")
        .into_iter()
        .find(|e| e["call_id"] == "rc-e2e-big" && e["state"] == "completed")
        .expect("big completed event");
    assert_eq!(big_ev["output_truncated"], true);
    assert_eq!(big_ev["h_summary"]["total_calls"], 1);
    assert_eq!(big_ev["h_summary"]["value_bytes"], 20002);

    let fail_res = runner
        .execute(
            CallId::new("rc-e2e-fail"),
            "run_code".into(),
            json!({ "code": "await h.read('sample.txt'); await h.write('before-throw.txt', 'retained'); console.log([{}, {}, {}].join(' ')); throw new Error('boom');", "rationale": "Verify failed run_code still records h_summary." }),
            CancellationToken::new(),
        )
        .await;
    assert!(fail_res.is_error);
    let failure: Value = serde_json::from_str(&fail_res.output).unwrap();
    let logs = failure["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0], "[object Object] [object Object] [object Object]");
    assert!(logs[1].as_str().unwrap().starts_with("hint: [object Object] is 3 times in the output."));
    assert_eq!(failure["applied_writes_retained"], true);
    let ack = &failure["applied_changes"][0];
    assert_eq!(ack["path"], "before-throw.txt");
    assert_eq!(ack["ok"], true);
    assert!(ack.get("change_id").is_none() && ack.get("hunks").is_none());
    let fail_ev = f
        .events(&sid, "tool.state")
        .into_iter()
        .find(|e| e["call_id"] == "rc-e2e-fail" && e["state"] == "failed")
        .expect("failed event");
    assert_eq!(fail_ev["h_summary"]["total_calls"], 2);
    assert_eq!(fail_ev["h_summary"]["by_tool"]["write"], 1);
    assert_eq!(fail_ev["h_summary"]["by_tool"]["read"], 1);
    assert_eq!(fail_ev["h_summary"]["error_count"], 0);
}

#[test]
fn removes_only_exact_duplicate_preflight_diagnostics() {
    let mut output = json!({"diagnostics":["a"], "preflight":{"diagnostics":["a"],"allow_squash":false}});
    dedup_preflight_diagnostics(output.as_object_mut().unwrap());
    assert_eq!(output, json!({"diagnostics":["a"], "preflight":{"allow_squash":false}}));
    output["preflight"]["diagnostics"] = json!(["b"]);
    dedup_preflight_diagnostics(output.as_object_mut().unwrap());
    assert_eq!(output["preflight"]["diagnostics"], json!(["b"]));
}

#[test]
fn object_hint_appends_only_to_model_logs_when_enabled() {
    let raw = vec!["[object Object]\n[object Object]\n[object Object]".to_owned()];
    assert!(matches!(
        model_view_run_code_logs(&raw, &HarnessFeatures::default(), None, None, None),
        std::borrow::Cow::Borrowed(_)
    ));
    let features = HarnessFeatures { object_object_hint: true, ..HarnessFeatures::default() };
    let projected = model_view_run_code_logs(&raw, &features, None, None, None);
    assert_eq!(&projected[..raw.len()], raw.as_slice());
    assert_eq!(projected.len(), raw.len() + 1);
    assert!(projected.last().unwrap().starts_with("hint: [object Object] is 3 times in the output."));
    let off = HarnessFeatures { object_object_hint: false, ..features };
    assert!(matches!(model_view_run_code_logs(&raw, &off, None, None, None), std::borrow::Cow::Borrowed(_)));
}

#[test]
fn annotate_log_truncation_only_when_dropped() {
    let mut clean = json!({"state": "completed"});
    annotate_log_truncation(&mut clean, None, None, None);
    assert!(clean.get("logs_truncated").is_none());
    let mut v = json!({"state": "failed"});
    annotate_log_truncation(&mut v, Some(true), Some(3), Some(1));
    assert_eq!(v["logs_truncated"], true);
    assert_eq!(v["dropped_log_calls"], 3);
    assert_eq!(v["dropped_error_calls"], 1);
}

#[test]
fn logs_truncated_hint_appends_when_truncated_and_borrows_otherwise() {
    let raw = vec!["ok".to_owned()];
    assert!(matches!(
        model_view_run_code_logs(&raw, &HarnessFeatures::default(), None, None, None),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(matches!(
        model_view_run_code_logs(&raw, &HarnessFeatures::default(), Some(false), Some(0), Some(0)),
        std::borrow::Cow::Borrowed(_)
    ));
    let projected = model_view_run_code_logs(&raw, &HarnessFeatures::default(), Some(true), Some(3), Some(1));
    assert_eq!(
        projected.as_ref(),
        &["ok".to_owned(), "[logs truncated: 3 console calls dropped, including 1 console.error]".to_owned()]
    );
}

#[test]
fn model_view_flags_unchanged_mutations_only() {
    let mk = |before: Option<&str>, after: &str| -> harness_tools::FileMutationResult {
        serde_json::from_value(json!({
            "change_id": "c", "path": "a.py", "operation": "replace",
            "before_rev_short": before.map(|_| "r0"), "before_blake3": before,
            "after_rev_short": "r0", "after_blake3": after, "unified_diff": ""
        }))
        .unwrap()
    };
    let noop = mk(Some("same"), "same");
    let changed = mk(Some("b0"), "b1");
    let created = mk(None, "b1");
    assert!(noop.is_unchanged() && !changed.is_unchanged() && !created.is_unchanged());
    for compact in [false, true] {
        let v = model_view_applied_changes(&[noop.clone(), changed.clone(), created.clone()], compact);
        assert_eq!(v[0]["unchanged"], true, "compact={compact}");
        assert!(v[1].get("unchanged").is_none() && v[2].get("unchanged").is_none(), "compact={compact}");
    }
}

#[test]
fn model_view_drops_diff_keeps_revs_and_hunks() {
    let c: harness_tools::FileMutationResult = serde_json::from_value(json!({
        "change_id": "c1", "path": "a.py", "operation": "replace",
        "before_rev_short": "r0", "before_blake3": "b0",
        "after_rev_short": "r1", "after_blake3": "b1",
        "unified_diff": "--- a/a.py\n+++ b/a.py\n@@ -3,2 +3,3 @@\n x\n--- y\n+y2\n+z\n"
    }))
    .unwrap();
    let changes = [c];
    let v = model_view_applied_changes(&changes, false);
    assert_eq!(
        model_view_applied_changes(&changes, true),
        json!([
            {"path":"a.py", "ok":true, "after_rev_short":"r1", "line_range":[4,5]}
        ])
    );
    let o = &v[0];
    assert!(o.get("unified_diff").is_none() && o.get("after_blake3").is_none());
    assert_eq!(o["after_rev_short"], "r1");
    assert_eq!(o["before_rev_short"], "r0");
    assert_eq!(o["lines_added"], 2);
    assert_eq!(o["lines_removed"], 1);
    assert_eq!(o["hunks"][0], "-3,2 +3,3");
}

/// Looking through the workspace takes up to half a second.
#[test]
fn json_is_checked_after_a_shell_command_that_names_a_json_file() {
    let dir = tempfile::tempdir().unwrap();
    let found_after = |cmd: &str| {
        let mut tracker = HSummaryTracker::default();
        tracker.note_shell_json(&json!({ "cmd": cmd }));
        std::fs::write(dir.path().join("data.json"), "{").unwrap();
        let nothing_written = json!({ "batch_id": 1, "changes": [], "squash_allowed": true });
        let mut report: BatchReport = serde_json::from_value(nothing_written).unwrap();
        tracker.add_shell_json_diagnostics(dir.path(), &mut report);
        report.diagnostics.into_iter().filter_map(|diagnostic| diagnostic.path).collect::<Vec<_>>()
    };
    assert_eq!(found_after("node fix.mjs data.JSON"), ["data.json"]);
    for only_a_format in
        ["gh pr list --json number", "cargo test --message-format=json", "curl -H Accept:application/json x"]
    {
        assert!(found_after(only_a_format).is_empty(), "{only_a_format}");
    }
}

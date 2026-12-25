use super::*;
use harness_types::ToolSurfaceMode;
use serde_json::json;

fn view<'a>(tool: &str, raw: &'a Value, features: &HarnessFeatures) -> Cow<'a, Value> {
    project_tool_result_with_context(tool, raw, features, None)
}

#[test]
fn object_object_hint_counts_occurrences_not_log_entries() {
    let twice = "[object Object]\n[object Object]".to_owned();
    assert_eq!(object_object_log_hint(&[]), None);
    assert_eq!(object_object_log_hint(std::slice::from_ref(&twice)), None);
    assert_eq!(
        object_object_log_hint(&[twice.clone(), "x=[object Object]".to_owned()]).as_deref(),
        Some("hint: [object Object] is 3 times in the output. An object was turned into a string (join, template literal); use JSON.stringify(x) or console.log(x)."),
    );
    assert!(object_object_log_hint(&[twice.clone(), twice]).unwrap().contains("4 times"));
}

#[test]
fn notes_about_the_logs_follow_them() {
    let logs = ["[object Object]".repeat(3)];
    let view = |hint, truncated| project_run_code_logs_for_model(&logs, Some(truncated), Some(7), Some(2), hint);
    assert!(matches!(view(false, false), Cow::Borrowed(_)));
    assert_eq!(
        view(true, true).as_ref(),
        [
            logs[0].clone(),
            object_object_log_hint(&logs).unwrap(),
            "[logs truncated: 7 console calls dropped, including 2 console.error]".to_owned(),
        ]
    );
}

#[test]
fn a_hint_about_evidence_is_shown_only_where_a_tool_can_follow_it() {
    let mut raw = bash_fixture();
    raw["evidence_hint"] = json!("use h.evidence_slice");
    for (tool_surface_mode, shown) in [(ToolSurfaceMode::ClassicTools, false), (ToolSurfaceMode::Compact2, true)] {
        let features = HarnessFeatures { tool_surface_mode, ..HarnessFeatures::default() };
        assert_eq!(view("bash", &raw, &features).get("evidence_hint").is_some(), shown);
    }
}

#[test]
fn compact_write_projection_preserves_raw_receipt_and_errors() {
    let raw = json!({
        "path": "a.txt", "change_id": "change-1", "before_rev_short": "from",
        "after_rev_short": "to", "after_blake3": "hash",
        "unified_diff": "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n a\n-b\n++++actual content\n c\n@@ -10 +10,0 @@\n-z\n",
    });
    assert!(matches!(view("edit", &raw, &HarnessFeatures::default()), Cow::Borrowed(_)));
    let features = HarnessFeatures { compact_edit_ack: true, ..HarnessFeatures::default() };
    for tool in ["write", "h.write", "edit", "h.edit"] {
        assert_eq!(
            view(tool, &raw, &features).as_ref(),
            &json!({"path":"a.txt", "ok":true, "after_rev_short":"to", "line_range":[2,11]})
        );
    }
    let off = HarnessFeatures { compact_edit_ack: false, ..features };
    assert!(matches!(view("edit", &raw, &off), Cow::Borrowed(_)));
    assert_eq!(raw["change_id"], "change-1");
    let error = json!({"code":"STALE_REVISION", "detail":{"actual_rev_short":"latest"}});
    assert!(matches!(project_file_mutation_ack("h.edit", &error), Cow::Borrowed(_)));
    assert_eq!(compact_file_mutation_ack("zero", None, ""), json!({"path":"zero", "ok":true}));
}

#[test]
fn classic_read_preview_bounds_only_model_view_with_real_line_continuations() {
    let long = "中".repeat(14_000);
    let raw = json!({"path":"a", "rev_short":"abcd", "start_line":3, "end_line":4,
        "content":format!("short\n{long}"), "numbered_content":format!("3: short\n4: {long}")});
    let view = classic_read_preview("read", &json!({}), &raw).unwrap();
    assert_eq!(view["numbered_content"], "3: short");
    assert_eq!(view["end_line"], 3);
    assert_eq!(view["next_start"], 4);
    assert!(view["hint"].as_str().unwrap().starts_with("Continue with start=next_start"));
    assert_eq!(view["rev_short"], "abcd");
    assert!(view.get("content").is_none());
    assert!(raw["content"].as_str().unwrap().ends_with(&long));
    let single = json!({"start_line":4, "end_line":4, "content":long, "numbered_content":format!("4: {long}")});
    let partial = classic_read_preview("read", &json!({"start":4}), &single).unwrap();
    assert_eq!(partial["partial_line"], true);
    assert_eq!(partial["next_start"], 4);
    assert!(partial["hint"].as_str().unwrap().starts_with("Read that line with start=end=next_start"));
    assert!(partial["numbered_content"].as_str().unwrap().ends_with('中'));
    assert!(classic_read_preview("read", &json!({"start":4,"end":4}), &single).is_none());
    assert!(classic_read_preview("other", &json!({}), &raw).is_none());
    assert!(classic_read_preview("read", &json!({}), &read_fixture()).is_none());
    let outline = json!({"outline":[{},{}],"numbered_content":format!("3: x\n52: {long}")});
    let outline = classic_read_preview("read", &json!({"outline_only":true}), &outline).unwrap();
    assert_eq!(outline["next_start"], 52);
    assert!(outline.get("outline").is_none());
}

fn grep_hit(path: &str, line: usize, text: &str) -> Value {
    json!({"path":path, "line":line, "text":text, "rev_short":"abcd1234"})
}

#[test]
fn a_direct_grep_lists_the_lines_of_each_file_once() {
    let mut first = grep_hit("a.rs", 7, "fn a() {");
    first["after"] = json!([{"line":8, "text":"    let b = 1;"}, {"line":9, "text":"    b"}]);
    let mut second = grep_hit("a.rs", 9, "    b");
    second["before"] = first["after"].clone();
    let raw = json!({"matches":[first, second, grep_hit("b.rs", 1, "b")], "returned_count":3, "truncated":false});
    for tool in ["grep", "h.grep"] {
        assert_eq!(
            view(tool, &raw, &HarnessFeatures::default()).into_owned(),
            json!({"matches":[
                {"path":"a.rs", "rev_short":"abcd1234", "text":"7: fn a() {\n8-     let b = 1;\n9:     b"},
                {"path":"b.rs", "rev_short":"abcd1234", "text":"1: b"},
            ], "returned_count":3, "truncated":false})
        );
    }
    for unknown in [json!({"matches":[{"path":"a.rs"}]}), json!({"error":"gone"})] {
        let shown = view("grep", &unknown, &HarnessFeatures::default());
        assert!(matches!(shown, Cow::Borrowed(_)), "{shown}");
    }
}

#[test]
fn direct_grep_output_is_capped_and_counts_what_is_missing() {
    let grep = |raw: &Value| {
        let shown = view("grep", raw, &HarnessFeatures::default()).into_owned();
        assert!(shown.to_string().len() <= 32 * 1024, "{} bytes", shown.to_string().len());
        shown
    };
    let file = |i: usize| format!("src/file{i}.rs");
    let many: Vec<_> = (0..200).map(|i| grep_hit(&file(i), i, &"x\"".repeat(100))).collect();
    let capped = grep(&json!({"matches":many, "returned_count":200, "truncated":false}));
    let shown = capped["matches"].as_array().unwrap();
    assert!(shown.len() > 60, "{} shown", shown.len());
    assert_eq!(shown.last().unwrap()["path"], file(shown.len() - 1));
    assert_eq!(
        (&capped["returned_count"], &capped["truncated"], &capped["omitted_matches"]),
        (&json!(shown.len()), &json!(true), &json!(200 - shown.len()))
    );
    let hint = capped["hint"].as_str().unwrap();
    assert!(hint.starts_with(&format!("{} of 200 matches", 200 - shown.len())), "{hint}");

    // Neither wide context nor a long list of skipped files may push the hit itself out.
    let mut wide = grep_hit("a.rs", 60, "needle");
    wide["before"] = (0..50).map(|i| json!({"line":i, "text":"y".repeat(2_000)})).collect();
    let skipped: Vec<_> =
        (0..5_000).map(|i| json!({"path":format!("assets/{i}.bin"), "reason":"binary file"})).collect();
    let raw = json!({"matches":[wide, grep_hit("a.rs", 61, "needle")], "returned_count":2, "truncated":false,
        "skipped":skipped});
    let capped = grep(&raw);
    assert_eq!(capped["matches"][0]["text"], "60: needle\n61: needle");
    assert_eq!((&capped["omitted_matches"], &capped["truncated"]), (&json!(0), &json!(true)));
    assert!(capped["hint"].as_str().unwrap().contains("some hits lost their context lines"));
    let listed = capped["skipped"].as_array().unwrap().len();
    assert!(listed > 20);
    assert_eq!(capped["omitted_skipped"], 5_000 - listed);

    // One hit that is too wide on its own is cut, not dropped.
    let huge = grep(&json!({"matches":[grep_hit("a.rs", 1, &"z".repeat(100_000))], "returned_count":1}));
    assert!(huge["matches"][0]["text"].as_str().unwrap().starts_with("1: zzz"));
    assert!(huge["omitted_matches"].is_null(), "{huge}");
}

fn read_fixture() -> Value {
    json!({"path":"sample.rs", "start_line":3, "end_line":6, "total_lines":8,
        "content":"first\r\n\r\n  中文: value\nlast", "rev_short":"12345678",
        "numbered_content":"3: first\n4: \n5:   中文: value\n6: last"})
}

fn bash_fixture() -> Value {
    json!({"job_id":"test", "status":"succeeded", "exit_code":0, "compressed":false,
        "timed_out":false,"cancelled":false,"stdout_truncated":false,"stderr_truncated":false,
        "stdout_lossy":false,"stderr_lossy":false,"cleanup_incomplete":false,
        "stdout":"build complete\r\n", "stderr":"lint notice\n", "output":"build complete\nlint notice",
        "output_ref":{"blake3":"0f"}, "output_meta_ref":{"blake3":"0e"}, "duration_ms":5})
}

/// The keys of a command that reach the model, without those that always do.
fn kept_of_bash(raw: &Value) -> Vec<String> {
    let view = project_tool_result("bash", raw).into_owned();
    let always = ["job_id", "status", "exit_code", "duration_ms"];
    view.as_object().unwrap().keys().filter(|key| !always.contains(&key.as_str())).cloned().collect()
}

fn assert_passthrough(name: &str, raw: &Value) {
    assert!(matches!(project_tool_result(name, raw), Cow::Borrowed(value) if std::ptr::eq(value, raw)));
}

#[test]
fn read_deduplicates_only_matching_numbered_lines() {
    let raw = read_fixture();
    let mut expected = raw.clone();
    expected.as_object_mut().unwrap().remove("content");
    for name in ["read", "h.read"] {
        assert_eq!(project_tool_result(name, &raw).as_ref(), &expected);
    }
    assert!(raw["content"].is_string());
    let mut final_newline = raw;
    final_newline["content"] = json!("first\r\n\r\n  中文: value\nlast\n");
    assert_eq!(project_tool_result("read", &final_newline).as_ref(), &expected);
}

#[test]
fn a_read_names_its_symbols_and_its_revision_once() {
    let kept = |change: &dyn Fn(&mut Value)| {
        let mut raw = read_fixture();
        raw["blake3"] = json!(format!("12345678{}", "0".repeat(56)));
        change(&mut raw);
        let view = project_tool_result("read", &raw).into_owned();
        ["content", "outline", "blake3"].into_iter().filter(|key| view.get(key).is_some()).collect::<Vec<_>>()
    };
    let symbols = |raw: &mut Value| {
        raw["content"] = json!("");
        raw["numbered_content"] = json!("3: fn a() {\n9: fn b() {");
        raw["outline"] = json!([{"line":3, "text":"fn a() {"}, {"line":9, "text":"fn b() {"}]);
    };
    assert!(kept(&|_| {}).is_empty());
    assert_eq!(kept(&symbols), ["content"]);
    let one_missing = |raw: &mut Value| {
        symbols(raw);
        raw["outline"].as_array_mut().unwrap().pop();
    };
    assert_eq!(kept(&one_missing), ["content", "outline"]);
    assert_eq!(kept(&|raw| raw["blake3"] = json!("0".repeat(64))), ["blake3"]);
}

#[test]
fn read_keeps_outline_empty_or_disagreeing_body() {
    let mut raw = read_fixture();
    for content in ["", "first\n\n  中文: value\nlast\r", "first\n\n  中文: value\nLAST"] {
        raw["content"] = json!(content);
        assert_passthrough("read", &raw);
    }
    for numbered in [json!(""), json!("3: first\n4: \n5:   中文: value"), json!(42)] {
        let mut raw = read_fixture();
        raw["numbered_content"] = numbered;
        assert_passthrough("read", &raw);
    }
}

#[test]
fn a_finished_command_is_its_output_with_the_flags_that_are_on() {
    let raw = bash_fixture();
    assert_eq!(kept_of_bash(&raw), ["output"]);
    for name in ["bash", "h.bash"] {
        assert_eq!(project_tool_result(name, &raw)["output"], raw["output"]);
    }
    let mut warned = raw.clone();
    warned["warnings"] = json!(["one", "two"]);
    warned["output"] = json!("build complete\nlint notice\n[warning: one]\n[warning: two]");
    assert_eq!(kept_of_bash(&warned), ["output", "warnings"]);
    for flag in BASH_FLAGS {
        let mut raw = raw.clone();
        raw[flag] = json!(true);
        assert!(kept_of_bash(&raw).contains(&flag.to_owned()), "{flag}");
    }
}

#[test]
fn source_and_facts_are_added_only_with_their_features() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.py"), "one\ntwo\n").unwrap();
    let mut raw = bash_fixture();
    raw["status"] = json!("failed");
    raw["exit_code"] = json!(1);
    raw["stdout"] = json!("  File \"a.py\", line 2, in f\n=== 1 failed, 2 passed in 0.05s ===\n");
    let mut plain = project_tool_result("bash", &raw).into_owned();
    raw["file_changes"] = json!([{"path": "a.py"}]);
    let view = |tool: &str, features: &HarnessFeatures| {
        project_tool_result_with_context(tool, &raw, features, Some(root.path())).into_owned()
    };

    let both = HarnessFeatures { trace_bundling: true, receipt_facts: true, ..HarnessFeatures::default() };
    let mut result = view("bash", &both);
    let mut added = |name: &str| result.as_object_mut().unwrap().remove(name).unwrap();
    assert_eq!(added("trace_bundle")["frames"][0]["lines"], json!(["1: one", "2: two"]));
    let facts = added("receipt_facts");
    assert_eq!(facts["verified_coverage"][0]["counts"]["passed"], 2);
    assert_eq!(facts["file_changes"], raw["file_changes"]);
    assert_eq!(result, plain);
    // The part of a saved output that a model asks for is no result of a command.
    for tool in ["evidence_slice", "h.evidence_slice"] {
        assert_eq!(view(tool, &both), raw);
        assert_eq!(project_tool_result_js_additive(tool, &raw, &both, Some(root.path())).as_ref(), &raw);
    }
    plain["file_changes"] = raw["file_changes"].clone();
    assert_eq!(view("bash", &HarnessFeatures::default()), plain);
}

#[test]
fn a_command_that_did_not_succeed_shows_its_streams_once() {
    for status in ["failed", "timed_out", "cancelled"] {
        let mut raw = bash_fixture();
        raw["status"] = json!(status);
        assert_eq!(kept_of_bash(&raw), ["stderr", "stdout"], "{status}");
        // Without any stream the output says why there is no text.
        raw["stdout"] = json!("");
        raw["stderr"] = json!("");
        assert_eq!(kept_of_bash(&raw), ["output", "stderr", "stdout"], "{status}");
    }
}

#[test]
fn text_that_is_not_a_repetition_stays() {
    for (field, value) in [
        ("output", json!("build complete")),
        ("output", json!("build complete\nlint notice extra")),
        ("stdout", json!("changed by the script")),
        ("warnings", json!(["missing notice"])),
        ("warnings", Value::Null),
    ] {
        let mut raw = bash_fixture();
        raw[field] = value;
        assert!(kept_of_bash(&raw).starts_with(&["output".to_owned(), "stderr".into(), "stdout".into()]), "{raw}");
    }
    let mut other = bash_fixture();
    other["stdout"] = json!(7);
    assert_passthrough("bash", &other);
    assert_passthrough("read", &json!({"error":"gone"}));
    assert_passthrough("read", &json!("raw text"));
    assert_passthrough("run_code", &read_fixture());
}

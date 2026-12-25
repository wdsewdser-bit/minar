use super::*;

fn lines() -> Vec<Value> {
    vec![
        json!({"type":"queue-operation","timestamp":"2026-12-15T05:00:00.000Z"}),
        json!({"type":"user","uuid":"u1","sessionId":"sess-1","timestamp":"2026-12-15T05:00:01.000Z","message":{"role":"user","content":"hello there"}}),
        // One assistant message in three lines (thinking, text, tool_use) with the same message.id.
        json!({"type":"assistant","uuid":"a1a","sessionId":"sess-1","timestamp":"2026-12-15T05:00:02.000Z","effort":"high","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":7},"content":[{"type":"thinking","thinking":"plan it","signature":"sig"}]}}),
        json!({"type":"assistant","uuid":"a1b","sessionId":"sess-1","timestamp":"2026-12-15T05:00:02.500Z","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":9},"content":[{"type":"text","text":"on it"}]}}),
        json!({"type":"assistant","uuid":"a1c","sessionId":"sess-1","timestamp":"2026-12-15T05:00:03.000Z","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":9},"content":[{"type":"tool_use","id":"toolu_1","name":"mcp__harness__run_code","input":{"code":"h.write('a.js','x')","rationale":"r"}}]}}),
        json!({"type":"user","uuid":"u2","sessionId":"sess-1","timestamp":"2026-12-15T05:00:10.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"ok"},{"type":"image","source":{}}],"is_error":false}]}}),
        json!({"type":"assistant","uuid":"a2","sessionId":"sess-1","timestamp":"2026-12-15T05:00:11.000Z","message":{"id":"msg_2","model":"claude-x","usage":{"input_tokens":6,"cache_read_input_tokens":120,"output_tokens":3},"content":[{"type":"thinking","thinking":"","signature":"abc"},{"type":"text","text":"done"}]}}),
        json!({"type":"user","uuid":"u3","isMeta":true,"sessionId":"sess-1","timestamp":"2026-12-15T05:00:12.000Z","message":{"role":"user","content":[{"type":"text","text":"reminder"}]}}),
        json!({"type":"system","timestamp":"2026-12-15T05:00:13.000Z"}),
    ]
}

fn change(at: &str, id: &str) -> ChangeRow {
    ChangeRow {
        at_ms: parse_ms(at).unwrap(),
        change_id: id.into(),
        path: "D:/w/repo/a.js".into(),
        content: "x\n".into(),
    }
}

#[test]
fn step_counts_match_the_jsonl_messages_and_inputs_are_verbatim() {
    let (doc, stats) = parse_lines(lines().into_iter(), "ses_x", Some("root"), "D:/w", &[]).unwrap();
    let steps = doc["steps"].as_array().unwrap();
    // Two assistant messages (four lines, joined by message.id) and two inputs of the user (a tool_result is none).
    assert_eq!((stats.assistant, stats.user), (2, 2));
    assert_eq!(steps.len(), 4);
    assert_eq!(doc["session_id"], "sess-1");
    let a = &steps[1];
    assert_eq!(a["model_name"], "claude-x");
    assert_eq!(a["reasoning_content"], "plan it");
    assert_eq!(a["message"], "on it");
    assert_eq!(a["reasoning_effort"], "high");
    assert_eq!(a["metrics"]["prompt_tokens"], 115);
    assert_eq!(a["metrics"]["completion_tokens"], 9);
    let call = &a["tool_calls"][0];
    assert_eq!(call["tool_call_id"], "toolu_1");
    assert_eq!(call["function_name"], "mcp__harness__run_code");
    assert_eq!(call["arguments"], json!({"code":"h.write('a.js','x')","rationale":"r"}));
    assert_eq!(a["observation"]["results"][0]["content"], "ok\n\n[image]");
    assert_eq!(a["observation"]["results"][0]["extra"]["timestamp"], "2026-12-15T05:00:10.000Z");
    // Redacted thinking has no text: it becomes a block of type other, which the kit accepts.
    assert!(steps[2].get("reasoning_content").is_none());
    assert_eq!(steps[2]["extra"]["makefun"]["blocks"][0]["kind"], "redacted_thinking");
    assert_eq!(steps[3]["extra"]["injected"], true);
    let ts: Vec<&str> = steps.iter().map(|s| s["timestamp"].as_str().unwrap()).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn system_prompt_from_request_shape_becomes_a_system_step_without_changing_counts() {
    let mut ls = lines();
    ls.insert(1, json!({"type":"api-request-shape","timestamp":"2026-12-15T05:00:00.500Z","shape":{"system":[{"type":"text","text":"You are a harness."},{"type":"text","text":"Be brief."}]}}));
    let (doc, stats) = parse_lines(ls.into_iter(), "ses_x", None, "D:/w", &[]).unwrap();
    assert_eq!((stats.assistant, stats.user), (2, 2));
    let steps = doc["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 5);
    assert_eq!(steps[0]["source"], "system");
    assert_eq!(steps[0]["extra"]["system_prompt"], true);
    assert_eq!(steps[0]["message"], "You are a harness.\n\nBe brief.");
    assert_eq!(steps[1]["step_id"], 2);
}

#[test]
fn derived_writes_attach_only_to_the_single_owning_run_code_call() {
    let owned = change("2026-12-15T05:00:05.000Z", "c1");
    let outside = change("2026-12-15T05:30:00.000Z", "c2");
    let (doc, stats) = parse_lines(lines().into_iter(), "ses_x", None, "D:/w", &[owned, outside]).unwrap();
    assert_eq!((stats.derived, stats.dropped_changes), (1, 1));
    assert_eq!(doc["steps"].as_array().unwrap().len(), 4); // no extra step
    let calls = doc["steps"][1]["tool_calls"].as_array().unwrap();
    let w: Vec<&Value> = calls.iter().filter(|c| c["function_name"] == "write").collect();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["extra"]["derived_from"], "minar file.change event");
    assert_eq!(w[0]["extra"]["parent_call_id"], "toolu_1");
    // No write in any other step.
    assert!(doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .all(|(i, s)| i == 1 || s["tool_calls"].as_array().is_none()));
}

#[test]
fn ambiguous_windows_are_dropped_and_non_run_code_calls_never_own_writes() {
    let mut ls = lines();
    // A second run_code call that overlaps with the first.
    ls.insert(5, json!({"type":"assistant","uuid":"a9","sessionId":"sess-1","timestamp":"2026-12-15T05:00:04.000Z","message":{"id":"msg_9","model":"claude-x","usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"tool_use","id":"toolu_9","name":"mcp__harness__run_code","input":{}}]}}));
    ls.insert(6, json!({"type":"user","uuid":"u9","sessionId":"sess-1","timestamp":"2026-12-15T05:00:09.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_9","content":"x"}]}}));
    let (_, stats) =
        parse_lines(ls.into_iter(), "ses_x", None, "D:/w", &[change("2026-12-15T05:00:05.000Z", "c1")]).unwrap();
    assert_eq!((stats.derived, stats.dropped_changes), (0, 1));
    let mut other = lines();
    other[4]["message"]["content"][0]["name"] = json!("mcp__harness__bash");
    let (_, stats) =
        parse_lines(other.into_iter(), "ses_x", None, "D:/w", &[change("2026-12-15T05:00:05.000Z", "c1")]).unwrap();
    assert_eq!(stats.derived, 0);
}

#[test]
fn parse_ms_handles_millis_and_plain_seconds() {
    assert_eq!(parse_ms("2026-12-15T09:46:30.442Z"), Some(1_797_327_990_442));
    assert_eq!(parse_ms("2026-12-15T09:46:30Z"), Some(1_797_327_990_000));
}

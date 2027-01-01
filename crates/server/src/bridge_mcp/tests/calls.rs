//! The listener, the token of a call, and the reply.

use super::*;
use crate::bridge_mcp::http::{bind_fetch_listener, handle_input_boundary};
use crate::text_picture::Reader;

#[test]
fn mcp_listener_rebinds_when_fetch_would_reject_the_allocated_port() {
    use std::net::{Ipv4Addr, SocketAddr};
    let mut candidates = [1719, 5060, 10080, 5062, 30000].into_iter();
    let (chosen, addr) = bind_fetch_listener(|| {
        let port = candidates.next().expect("expected an allowed candidate");
        Ok((port, SocketAddr::from((Ipv4Addr::LOCALHOST, port))))
    })
    .unwrap();
    assert_eq!(chosen, 5062);
    assert_eq!(addr.port(), 5062);
    assert_eq!(candidates.next(), Some(30000));
}

#[tokio::test]
async fn report_blocker_stops_native_step_after_recording_the_ok_result() {
    let srv = BridgeMcpServer::new();
    let base_token = srv.register_session("blocked", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    for sdk in [false, true] {
        let actor_cancel = CancellationToken::new();
        let provider_cancel = actor_cancel.child_token();
        let control = Arc::new(harness_runtime::TurnInputControl::default());
        let token = if sdk { "scoped-blocker" } else { &base_token };
        srv.bind_bridge_turn(
            "blocked",
            "run".into(),
            &provider_cancel,
            CancellationToken::new(),
            sdk.then(|| (token.to_owned(), control.clone())),
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        let (status, Json(result)) = handle_mcp_tool(
            State(srv.inner.clone()),
            headers.clone(),
            Json(McpToolRequest {
                tool: "report_blocker".into(),
                arguments: json!({"summary": "No input"}),
                call_id: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["ok"], true);
        assert_eq!(result["output"], "ok");
        assert!(!actor_cancel.is_cancelled());
        assert_eq!(provider_cancel.is_cancelled(), !sdk);
        if sdk {
            let Json(boundary) = handle_input_boundary(State(srv.inner.clone()), headers).await.unwrap();
            assert_eq!(boundary["waiting"], true);
        }
        let completed = srv.take_completed("blocked");
        assert_eq!(completed[0].2.reported_blocker(), Some("No input"));
    }
}

#[tokio::test]
async fn loopback_rejects_bad_token_and_forwards_allowed_tool() {
    let srv = BridgeMcpServer::new();
    let tok = srv.register_session("s1", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let (ep, tok2, _) = srv.session_env("s1").unwrap();
    assert_eq!(tok, tok2);
    let addr = ep.strip_prefix("http://").unwrap().strip_suffix("/mcp/tool").unwrap();

    let (st1, _) = raw_post(addr, "wrong-token", r#"{"tool":"read","arguments":{"path":"a.txt"}}"#).await;
    assert_eq!(st1, 401);

    let (st2, body2) = raw_post(addr, &tok, r#"{"tool":"read","arguments":{"path":"Cargo.toml"}}"#).await;
    assert_eq!(st2, 200);
    let body: Value = serde_json::from_str(body2.trim()).unwrap();
    assert_eq!(body["ok"], true);
    assert!(body["output"].as_str().unwrap().contains("Cargo.toml"));
    let (_, a) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"a"}}"#).await;
    let (_, b) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"b"}}"#).await;
    let parse = |s: &str| {
        let v: Value = serde_json::from_str(s.trim()).unwrap();
        serde_json::from_str::<Value>(v["output"].as_str().unwrap()).unwrap()["call_id"].clone()
    };
    assert_ne!(parse(&a), parse(&b), "MCP-local request ids must not merge persistent cards across turns");
}

/// Only `there.rs` can be read. For `moved.rs` the tool also has some advice.
struct MissingFiles;

impl ToolRunner for MissingFiles {
    fn execute(&self, _: CallId, _: String, input: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
        let missing = ToolExecResult::failed("no such file");
        let result = match input["path"].as_str().unwrap() {
            "there.rs" => ToolExecResult::ok_readonly("fn main() {}"),
            "moved.rs" => missing.with_harness_note("harness_runtime", "It is src/moved.rs now."),
            _ => missing,
        };
        Box::pin(async move { result })
    }
}

/// The texts that a client gets when it reads `path`.
async fn read(srv: &BridgeMcpServer, token: &str, path: &str) -> Vec<String> {
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-token", token.parse().unwrap());
    let request = McpToolRequest { tool: "read".into(), arguments: json!({"path": path}), call_id: None };
    let (_, Json(answer)) = handle_mcp_tool(State(srv.inner.clone()), headers, Json(request)).await;
    answer["content"].as_array().unwrap().iter().map(|block| block["text"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn a_client_reads_the_note_that_belongs_to_a_result() {
    let srv = BridgeMcpServer::new();
    let token = srv.register_session("s", PathBuf::from("."), Arc::new(MissingFiles)).unwrap();
    let note = harness_types::format_harness_note("harness_runtime", "It is src/moved.rs now.");
    assert_eq!(read(&srv, &token, "moved.rs").await, ["no such file", &note]);
    assert_eq!(read(&srv, &token, "there.rs").await, ["fn main() {}"]);
}

#[tokio::test]
async fn a_client_that_repeats_a_failing_call_is_told_so_and_stopped_in_the_end() {
    let srv = BridgeMcpServer::new();
    let token = srv.register_session("s", PathBuf::from("."), Arc::new(MissingFiles)).unwrap();
    let step = CancellationToken::new();
    srv.bind_bridge_turn("s", "run".into(), &step, CancellationToken::new(), None);

    // A call that works ends the count.
    for path in ["gone.rs", "gone.rs", "there.rs", "gone.rs", "gone.rs", "there.rs"] {
        assert_eq!(read(&srv, &token, path).await.len(), 1, "{path}");
    }
    let mut told = Vec::new();
    for n in 1..=31 {
        if let [_, note] = &read(&srv, &token, "gone.rs").await[..] {
            told.push((n, if note.contains("keeps failing") { "nudge" } else { "hint" }));
        }
    }
    let expected = [(3, "nudge"), (8, "hint"), (11, "nudge"), (16, "hint"), (19, "nudge"), (24, "hint"), (27, "nudge")];
    assert_eq!(told, expected);
    assert!(
        !step.is_cancelled() && srv.take_completed("s").iter().all(|(_, _, result)| result.reported_stop().is_none())
    );

    read(&srv, &token, "gone.rs").await;
    let (_, _, last) = srv.take_completed("s").pop().unwrap();
    assert!(last.reported_stop().unwrap().2.starts_with("tool loop: same call failed 8 times"));
    assert!(step.is_cancelled(), "the client cannot go on");
}

#[tokio::test]
async fn a_large_result_goes_as_pictures_only_where_the_model_reads_them() {
    let srv = BridgeMcpServer::new();
    srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let logs = vec!["let total = first + second; // 合计"; 400];
    let output = json!({"ok":true,"logs":logs,"value":7}).to_string();
    let result = ToolExecResult::ok_readonly(output);
    let content = |tool: &'static str, result: ToolExecResult| {
        let reg = srv.inner.sessions.lock().unwrap().get("s").unwrap().clone();
        async move { call::model_content(&reg, tool, &result, None, None).await }
    };
    let types = |blocks: &[Value]| blocks.iter().map(|b| b["type"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(types(&content("run_code", result.clone()).await), ["text"], "off");

    srv.set_text_pictures("s", Some(Reader::new("claude-opus-5-6", None)));
    let blocks = content("run_code", result.clone()).await;
    assert_eq!(types(&blocks), ["text", "image", "image", "text"]);
    assert!(!blocks[0]["text"].as_str().unwrap().contains("first + second"));
    assert_eq!(blocks[1]["mimeType"], "image/png");
    assert_eq!(blocks[3]["text"], "[run_code] return: 7", "what the host says stays text");

    assert_eq!(types(&content("history", result.clone()).await), ["text"], "the exact words");
    assert_eq!(
        types(&content("ledger_read", result.clone()).await),
        ["text"],
        "exact stored key listing is never drawn"
    );
    assert_eq!(types(&content("run_code", ToolExecResult { is_error: true, ..result }).await), ["text"]);
}

#[tokio::test]
async fn a_window_gets_each_rule_for_reading_pictures_once() {
    let srv = BridgeMcpServer::new();
    srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    srv.set_text_pictures("s", Some(Reader::new("claude-opus-5-6", None)));
    let note = |window: Option<&'static str>, line: &'static str| {
        let reg = srv.inner.sessions.lock().unwrap().get("s").unwrap().clone();
        let result = ToolExecResult::ok_readonly(json!({"ok":true,"logs":vec![line; 400]}).to_string());
        async move {
            let blocks = call::model_content(&reg, "run_code", &result, window, None).await;
            assert_eq!(blocks[1]["type"], "image");
            blocks[0]["text"].as_str().unwrap().to_owned()
        }
    };
    let (plain, wide) = ("let total = first + second;", "合计，let total = first + second; — 已完成");
    let first = note(Some("one"), plain).await;
    assert!(first.contains("many steps later. A grey ¶") && !first.contains("pink"));
    assert_eq!(note(Some("one"), plain).await, "The pictures below are the text of this result.");
    let new = note(Some("one"), wide).await;
    assert!(new.contains("are pink") && new.contains("never the number.\n‹1›—") && !new.contains("grey"), "{new}");
    let pieces = note(Some("one"), wide).await;
    assert_eq!(pieces, "The pictures below are the text of this result.\n‹1›—", "the pieces belong to the result");
    assert_eq!(note(Some("two"), plain).await, first, "a new window");
    assert_eq!(note(None, plain).await, first);
    assert_eq!(note(None, plain).await, first, "the window is not known");
}

#[tokio::test]
async fn a_result_that_the_window_already_holds_comes_whole_and_with_a_note() {
    let srv = BridgeMcpServer::new();
    srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let logs: Vec<_> = (0..80).map(|n| format!("def function_number_{n}(first, second): return first")).collect();
    let result = ToolExecResult::ok_readonly(json!({"ok":true,"logs":logs}).to_string());
    let content = |window: Option<&'static str>, tool: &'static str| {
        let (reg, result) = (srv.inner.sessions.lock().unwrap().get("s").unwrap().clone(), result.clone());
        async move { call::model_content(&reg, tool, &result, window, None).await }
    };
    let first = content(Some("one"), "run_code").await;
    assert_eq!(first.len(), 1);
    let again = content(Some("one"), "run_code").await;
    assert_eq!(again[0], first[0], "nothing is held back");
    assert!(again[1]["text"].as_str().unwrap().starts_with("[harness] 80 lines above were already shown"));
    assert_eq!(content(Some("one"), "history").await.len(), 1);
    assert_eq!(content(Some("two"), "run_code").await.len(), 1, "a new window");
    assert_eq!(content(None, "run_code").await.len(), 1, "the window is not known");
}

#[tokio::test]
async fn after_the_first_pictures_a_text_result_says_to_edit_from_memory() {
    let srv = BridgeMcpServer::new();
    srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    srv.set_text_pictures("s", Some(Reader::new("claude-opus-5-6", None)));
    let reg = srv.inner.sessions.lock().unwrap().get("s").unwrap().clone();
    let result = |lines: usize| {
        ToolExecResult::ok_readonly(json!({"ok":true,"logs":vec!["let total = first + second;"; lines]}).to_string())
    };
    let reminds =
        |blocks: &[Value]| blocks.iter().any(|b| b["text"].as_str().is_some_and(|t| t.contains("from memory")));

    assert!(!reminds(&call::model_content(&reg, "run_code", &result(1), None, None).await), "nothing was drawn yet");
    let drawn = call::model_content(&reg, "run_code", &result(400), None, None).await;
    assert!(drawn.iter().any(|b| b["type"] == "image") && !reminds(&drawn));

    // The next call gets a new copy of the registration.
    let reg = srv.inner.sessions.lock().unwrap().get("s").unwrap().clone();
    let blocks = call::model_content(&reg, "run_code", &result(1), None, None).await;
    assert!(blocks[0]["text"].as_str().unwrap().contains("first + second"));
    assert!(reminds(&blocks[1..]));
    assert!(!reminds(&call::model_content(&reg, "history", &result(1), None, None).await));

    // Behind the pictures of a short output too, but not of another tool.
    let types = |blocks: &[Value]| blocks.iter().map(|b| b["type"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let short = call::model_content(&reg, "run_code", &result(25), None, None).await;
    assert_eq!(types(&short), ["text", "image", "text"]);
    assert!(reminds(&short[2..]));
    let read = ToolExecResult::ok_readonly("let total = first + second;\n".repeat(25));
    assert_eq!(types(&call::model_content(&reg, "read", &read, None, None).await), ["text", "image"]);
}

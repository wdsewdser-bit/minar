//! Turns that work on the files of a workspace.

use serde_json::json;

use super::{request_of, tool_outputs};
use crate::support::TestServer;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_compact_tools_read_and_write_files_of_the_workspace() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("compact", "ultra_saver").await;
    let workspace = server.workspace(&chat);
    std::fs::write(workspace.join("hello.txt"), "line1-alpha\nline2-beta\n").unwrap();
    // The reason for a call is welcome, but nothing waits for it.
    let read = "return 'WITHOUT A REASON: ' + (await h.read('hello.txt')).content;";
    server.model.push_call("run_code", json!({"code": read}));
    let read = "const r = await h.read('hello.txt'); return r.content;";
    server.model.push_call("run_code", json!({"code": read, "rationale": "Read hello.txt to verify its contents"}));
    let write = "return await h.write('created.txt', 'written-by-gateway\\n');";
    server.model.push_call("run_code", json!({"code": write, "rationale": "Create created.txt in the workspace"}));
    server.model.push_text(&["all-tools-verified"]);

    let turn = chat.turn("Run tools").await;
    assert_eq!(turn.answer()["data"]["text"], "all-tools-verified");
    assert_eq!(std::fs::read_to_string(workspace.join("created.txt")).unwrap(), "written-by-gateway\n");
    assert_eq!(turn.all("permission.requested").len(), 1, "only the write needs a permission");
    assert!(!turn.all("preflight.checked").is_empty(), "the written file was not checked");
    let requests = server.model.take_requests();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        let tools = request.tools_schema["tools"].as_array().unwrap();
        let offers = |name: &str| tools.iter().any(|tool| tool["name"] == name);
        assert!(offers("run_code") && offers("effort") && !offers("read"));
    }
    let outputs = tool_outputs(&requests[3]);
    assert!(outputs.contains("WITHOUT A REASON: line1-alpha"), "{outputs}");
    assert_eq!(outputs.matches("line1-alpha").count(), 2, "{outputs}");
    assert!(!outputs.contains("MISSING_RATIONALE"), "{outputs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_write_leaves_no_file_and_the_model_is_told() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("classic", "vanilla_classic").await;
    let workspace = server.workspace(&chat);
    std::fs::write(workspace.join("hello.txt"), "line1-alpha\nline2-beta\n").unwrap();
    server.model.push_call("read", json!({"path": "hello.txt"}));
    server.model.push_call("write", json!({"path": "should_not_exist.txt", "content": "nope"}));
    chat.send("Read, then write").await;
    let turn = chat.finish("reject").await;
    assert_eq!(turn.all("permission.requested").len(), 1);
    assert!(!workspace.join("should_not_exist.txt").exists());
    let last = server.model.take_requests().pop().unwrap();
    let outputs = tool_outputs(&last);
    assert!(outputs.contains("line2-beta") && outputs.contains("PERMISSION_DENIED"), "{outputs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_without_a_reason_runs_whether_reasons_are_asked_for_or_not() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let features = json!({"tool_surface_mode": "compact_2", "enable_rationale": on});
        let mut chat = super::chat_with(&server, &format!("reasons-{on}"), features).await;
        server.model.push_call("run_code", json!({"code": "return 42;"}));
        let outputs = tool_outputs(&request_of(&server, &mut chat, "no reason").await);
        assert!(outputs.contains("42") && !outputs.contains("MISSING_RATIONALE"), "{on}: {outputs}");
    }
}

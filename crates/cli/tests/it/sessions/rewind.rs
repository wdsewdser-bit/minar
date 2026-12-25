//! Back to an earlier turn, with the conversation, the files or both, and a summary in place of the turns.

use serde_json::{json, Value};

use crate::support::{command, Chat, TestServer};

const REASON: &str = "Write the requested snapshot for the rewind contract test";

/// The messages of the last request of this turn, which may first write to state.txt.
async fn turn(server: &TestServer, chat: &mut Chat, number: usize, write: Option<&str>) -> String {
    if let Some(text) = write {
        let code = format!("return await h.write('state.txt', '{text}\\n', {{force:true}});");
        server.model.push_call("run_code", json!({"code": code, "rationale": REASON}));
    }
    server.model.push_text(&[&format!("done-{number}")]);
    let request = super::request_of(server, chat, &format!("turn-{number}")).await;
    serde_json::to_string(&request.messages).unwrap()
}

/// Another device sees the same state. Returns the frames that it got when it came.
async fn same_on_another_device(server: &TestServer, chat: &mut Chat) -> Vec<Value> {
    let mut another = Chat::follow(server.connect("another").await, &chat.session_id, None).await;
    let frames = another.take_queued();
    assert_eq!(chat.view("tower").await, another.view("tower").await);
    frames
}

/// Every mode starts from two turns of its own, so that no mode hides what another one did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revert_takes_back_the_conversation_the_files_or_both() {
    let server = TestServer::start(None).await;
    for mode in ["context_only", "files_only", "both"] {
        let mut chat = server.chat(mode, "ultra_saver").await;
        let state = server.workspace(&chat).join("state.txt");
        let state = || std::fs::read_to_string(&state).unwrap();
        turn(&server, &mut chat, 1, Some("v1")).await;
        let target = chat.view("tower").await["active_checkpoint_id"].clone();
        let messages = turn(&server, &mut chat, 2, Some("v2")).await;
        assert!(messages.contains("turn-1") && messages.contains("turn-2"));
        assert_eq!(state(), "v2\n");

        let before = chat.view("tower").await;
        assert_ne!(before["active_checkpoint_id"], target);
        let revert = json!({
            "session_id": chat.session_id,
            "expected_seq": before["view_revision"],
            "target_checkpoint_id": target,
            "mode": mode,
            "command": command(),
        });
        let result = chat.call("session.revert", revert.clone()).await;
        assert_eq!(chat.call("session.revert", revert.clone()).await, result, "the same command again");
        assert_eq!(state(), if mode == "context_only" { "v2\n" } else { "v1\n" });
        same_on_another_device(&server, &mut chat).await;
        let messages = turn(&server, &mut chat, 3, None).await;
        assert!(messages.contains("turn-1") && messages.contains("turn-3"), "{mode}: {messages}");
        assert_eq!(messages.contains("turn-2"), mode == "files_only", "{mode}: {messages}");
        assert_eq!(messages.contains("done-2"), mode == "files_only", "{mode}: {messages}");

        turn(&server, &mut chat, 4, Some("v4")).await;
        let mut missing = revert;
        missing["expected_seq"] = chat.view("tower").await["view_revision"].clone();
        missing["target_checkpoint_id"] = json!("missing");
        missing["command"] = command();
        assert_eq!(chat.refused("session.revert", missing.clone()).await, -32004);
        let mut squash = missing;
        squash["mode"] = json!("rewind_squash");
        squash["target_checkpoint_id"] = target;
        let mut stale = squash.clone();
        stale["expected_seq"] = json!("0");
        assert_eq!(chat.refused("session.compact", stale).await, -32005);
        squash["command"] = command();
        let result = chat.call("session.compact", squash).await;
        assert_eq!(result["squash_outcome"]["outcome"], "executed");
        assert_eq!(state(), "v4\n", "a summary changes no file");
        let messages = turn(&server, &mut chat, 5, None).await;
        for text in ["system_squash", "state.txt", "v4", REASON] {
            assert!(messages.contains(text), "{mode}: no {text} in {messages}");
        }

        let frames = same_on_another_device(&server, &mut chat).await;
        let snapshots = frames.iter().filter(|frame| frame["method"] == "subscription.snapshot");
        let events = snapshots.flat_map(|frame| frame["params"]["timeline"].as_array().unwrap());
        let changes: Vec<_> = events.filter(|event| event["type"] == "context.activated").collect();
        assert!(!changes.is_empty(), "{frames:?}");
        assert!(changes.iter().all(|event| event["data"]["active_message_ids"].is_array()), "{changes:?}");
    }
}

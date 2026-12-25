//! A device that loses its connection, or whose server starts again, goes on where it was.

use std::time::Duration;

use serde_json::json;

use crate::support::{gseq, hello, Chat, TestServer};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_that_comes_back_gets_what_it_missed_once() {
    let server = TestServer::start(None).await;
    for preset in ["ultra_saver", "vanilla_classic"] {
        let mut chat = server.chat(preset, preset).await;
        let machine = chat.call("features.get", json!({"scope": "machine"})).await;
        assert_eq!(machine["active_preset"], preset);
        server.model.push_text(&["hello ", "streaming ", "world!"]);
        let turn = chat.turn("Say hello").await;
        assert!(!turn.live.is_empty(), "{preset}: the answer did not grow");
        assert_eq!(turn.answer()["data"]["text"], "hello streaming world!", "{preset}");
        let prefetches = turn.all("prefetch.completed");
        assert_eq!(prefetches[0]["data"]["action"], "skipped", "{preset}");
        assert!(gseq(turn.answer()) > 0);

        let Chat { ws, session_id, cursor, .. } = chat;
        drop(ws);
        let mut other = Chat::follow(server.connect("other").await, &session_id, None).await;
        server.model.push_text(&["missed ", "while ", "offline"]);
        other.turn("Turn while offline").await;

        let mut chat = Chat::follow(server.connect(preset).await, &session_id, Some(cursor.clone())).await;
        let missed = chat.take_queued_events();
        let places: Vec<u64> = missed.iter().map(gseq).collect();
        assert!(places[0] > gseq(&cursor) && places.is_sorted_by(|a, b| a < b), "{preset}: {cursor} {places:?}");
        let last = missed.iter().rfind(|event| event["type"] == "message.finalized").expect("the missed answer");
        assert_eq!(last["data"]["text"], "missed while offline", "{preset}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_answer_does_not_grow_again_after_a_reconnect() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("steps", "ultra_saver").await;
    server.model.push_call("run_code", json!({"code": "return 1;"}));
    server.model.push_text(&["one ", "two ", "three"]);
    let turn = chat.turn("Two steps").await;
    let answer = turn.answer();
    assert!(!turn.live.is_empty());
    assert!(turn.live.iter().all(|live| live["message_id"] == answer["data"]["message_id"]), "{:?}", turn.live);
    let revisions: Vec<u64> = turn.live.iter().map(|live| live["rev"].as_str().unwrap().parse().unwrap()).collect();
    assert!(revisions[0] > 0 && revisions.is_sorted_by(|a, b| a < b), "{revisions:?}");

    let mut cursor = chat.cursor.clone();
    cursor["gseq"] = answer["gseq"].clone();
    let mut again = Chat::follow(server.connect("steps").await, &chat.session_id, Some(cursor)).await;
    let mut frames = again.take_queued();
    while let Ok(frame) = tokio::time::timeout(Duration::from_millis(120), again.frame()).await {
        frames.push(frame);
    }
    assert!(!frames.iter().any(|frame| frame["method"] == "stream.snapshot"), "{frames:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_goes_on_after_a_restart_of_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let (session_id, first) = {
        let server = TestServer::start_at(dir.path(), None).await;
        let mut chat = server.chat("before", "ultra_saver").await;
        let turn = chat.turn("Turn before the restart").await;
        (chat.session_id.clone(), turn.answer()["run_id"].as_str().unwrap().to_owned())
    };
    let server = TestServer::start_at(dir.path(), None).await;
    let mut chat = Chat::follow(server.connect("after").await, &session_id, None).await;
    server.model.push_text(&["after-restart"]);
    let turn = chat.turn("Turn after the restart").await;
    assert_eq!(turn.answer()["data"]["text"], "after-restart");
    let second = turn.answer()["run_id"].as_str().unwrap();
    assert!(first.ends_with("-run-1") && second.ends_with("-run-2"), "{first} {second}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_finds_its_calls_its_session_and_the_text_in_it() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("page", "vanilla_classic").await;
    let mut ws = server.connect_ws(&server.pair_web("second page")).await;
    let known = hello(&mut ws, "second page").await["capabilities"]["methods"].clone();
    for method in [
        "session.create",
        "session.list",
        "history.search",
        "session.revert",
        "session.compact",
        "turn.send",
        "turn.interrupt",
        "permission.reply",
        "tier.set",
        "features.set",
        "event.subscribe",
    ] {
        assert!(known.as_array().unwrap().contains(&json!(method)), "{method} is not among {known}");
    }
    let session = json!({"session_id": chat.session_id});
    let list = chat.call("session.list", json!({})).await;
    let listed = |item: &serde_json::Value| item["session_id"] == session["session_id"];
    assert!(list["items"].as_array().unwrap().iter().any(listed), "{list}");
    let ledger = chat.call("ledger.get", session.clone()).await;
    assert!(ledger["notes"].is_array(), "{ledger}");
    assert_eq!(chat.refused("artifact.get", json!({})).await, -32007, "a call without a service behind it");

    server.model.push_text(&["found in the answer"]);
    chat.turn("found in the question").await;
    let mut search = json!({"session_id": session["session_id"], "query": "found in the", "limit": 1});
    let newest = chat.call("history.search", search.clone()).await;
    assert_eq!(newest["hits"][0]["role"], "assistant", "{newest}");
    assert_eq!(newest["hits"][0]["snippet"], "found in the answer");
    search["cursor"] = newest["next_cursor"].clone();
    let older = chat.call("history.search", search).await;
    assert_eq!(older["hits"][0]["role"], "user", "{older}");
    assert_eq!(older["hits"][0]["snippet"], "found in the question");
    assert_eq!(older["through_seq"], newest["through_seq"]);
}

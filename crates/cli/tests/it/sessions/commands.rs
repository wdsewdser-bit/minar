//! What the server does with calls that come twice, too late or too often.

use std::time::Duration;

use harness_types::ModelEvent;
use serde_json::{json, Value};

use crate::support::{command, Chat, TestServer};

/// Sends the same command twice, as a device does that got no answer.
async fn twice(chat: &mut Chat, method: &str, params: Value) -> Value {
    let first = chat.call(method, params.clone()).await;
    let second = chat.call(method, params).await;
    assert_eq!(first, second, "{method}");
    first
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_command_runs_once_and_a_late_interrupt_spares_the_next_run() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("commands", "vanilla_classic").await;
    let session = json!({
        "workspace_id": "repeated",
        "title": "Repeated",
        "baseline_tier": "med",
        "policy_id": "default",
        "command": command(),
    });
    twice(&mut chat, "session.create", session).await;
    let list = chat.call("session.list", json!({})).await;
    let made = list["items"].as_array().unwrap().iter().filter(|item| item["title"] == "Repeated");
    assert_eq!(made.count(), 1);

    let _held = server.model.push_held("the slow half", " and the rest");
    let turn = json!({
        "session_id": chat.session_id,
        "content": [{"type": "text", "text": "Slow turn"}],
        "delivery": "queue",
        "command": command(),
    });
    twice(&mut chat, "turn.send", turn).await;
    let started = chat.events_until("run.started").await;
    let run = started.last().unwrap()["run_id"].clone();
    // The model has begun to answer. A run that ends before it asks the model leaves its answer to the next one.
    while chat.frame().await["method"] != "stream.snapshot" {}
    let interrupt = json!({"session_id": chat.session_id, "run_id": run, "command": command()});
    assert_eq!(twice(&mut chat, "turn.interrupt", interrupt).await["status"], "requested");
    chat.finish("once").await;

    let text = |text: &str| ModelEvent::TextDelta { text: text.to_owned() };
    let end = ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None };
    server.model.push_events(vec![text("second-"), text("ok"), end], Duration::from_millis(80));
    chat.send("Second turn").await;
    let late = json!({"session_id": chat.session_id, "run_id": run, "command": command()});
    assert_eq!(chat.call("turn.interrupt", late).await["status"], "already_terminal");
    let turn = chat.finish("once").await;
    assert_eq!(turn.answer()["data"]["finish"], "stop");
    assert_eq!(turn.answer()["data"]["text"], "second-ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_changes_only_from_its_current_state() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("settings", "vanilla_classic").await;
    chat.turn("first").await;
    chat.turn("second").await;
    let timeline = json!({"session_id": chat.session_id, "include": "timeline", "limit": 50});
    let timeline = chat.call("session.get", timeline).await;
    assert!(timeline["messages"].as_array().unwrap().len() >= 4, "{timeline}");
    assert!(chat.view("tower").await["tower_summary"]["epoch_id"].is_string());

    let current = chat.view("summary").await["view_revision"].clone();
    let change = |seen: &Value, patch: Value| json!({"session_id": chat.session_id, "expected_seq": seen, "patch": patch, "command": command()});
    let stale = change(&json!("1"), json!({"title": "Stale"}));
    let unknown = change(&current, json!({"unsupported_knob": 42}));
    let renamed = change(&current, json!({"title": "Renamed"}));
    assert_eq!(chat.refused("session.update", stale).await, -32005);
    assert_eq!(chat.refused("session.update", unknown).await, -32019);
    twice(&mut chat, "session.update", renamed).await;
    let list = chat.call("session.list", json!({})).await;
    assert_eq!(list["items"][0]["title"], "Renamed", "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_does_not_fit_into_the_queue_is_cancelled() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("queue", "vanilla_classic").await;
    // The first turn runs longer than the test.
    let word = ModelEvent::TextDelta { text: "x".to_owned() };
    server.model.push_events(vec![word.clone(), word], Duration::from_secs(600));
    chat.send("blocker").await;
    chat.events_until("run.started").await;
    for n in 0..68 {
        chat.send_with(&format!("flood-{n}"), json!({"delivery": "queue"})).await;
    }
    chat.events_until("input.cancelled").await;
}

//! The command chat, and what a browser in the same session sees and does.

use std::time::Duration;

use harness_types::ModelEvent;
use serde_json::{json, Value};

use crate::support::{command, rpc_result, Chat, Client, FakeModel, TestServer};

/// Stops the run that the browser sees next.
async fn stop(browser: &mut Chat) {
    let started = browser.events_until("run.started").await.pop().unwrap();
    interrupt(browser, &started["data"]["run_id"]).await;
}

async fn interrupt(browser: &mut Chat, run: &Value) {
    let params = json!({"session_id": browser.session_id, "run_id": run, "command": command()});
    browser.call("turn.interrupt", params).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_sees_a_run_of_the_client_and_can_stop_it() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let _held = server.model.push_held("the first half", " and the rest");
    let mut run = client.start(&["run", "Work for long", "--json"]);
    run.prints("the first half").await;

    let mut browser = server.connect("browser").await;
    let sessions = rpc_result(&mut browser, "list", "session.list", json!({})).await;
    let session = sessions["items"][0]["session_id"].as_str().unwrap().to_owned();
    let mut browser = Chat::follow(browser, &session, None).await;
    let frames = browser.take_queued();
    let shown = |part: &str| -> Vec<&Value> {
        frames.iter().filter_map(|frame| frame["params"][part].as_array()).flatten().collect()
    };
    assert!(shown("live_blocks").iter().any(|block| block["text"] == "the first half"), "{frames:?}");
    let timeline = shown("timeline");
    let event = |kind: &str| timeline.iter().find(|event| event["type"] == kind).expect("in the history");
    assert_eq!(event("input.enqueued")["data"]["text"], "Work for long");
    assert_eq!(browser.view("summary").await["summary"]["state"], "running");
    interrupt(&mut browser, &event("run.started")["data"]["run_id"]).await;
    let ran = run.end().await;
    assert_eq!(ran.code, Some(130), "{}", ran.notices);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_chat_shows_what_the_browser_starts_and_stops() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let mut browser = server.chat("browser", "vanilla_classic").await;
    browser.turn("An earlier question").await;
    let mut chat = client.start(&["chat", "--session", &browser.session_id]);
    chat.prints("[user] An earlier question").await;
    chat.says("> ").await;

    let _held = server.model.push_held("the first half", " and the rest");
    browser.send("A question from the browser").await;
    chat.prints("[user] A question from the browser").await;
    chat.prints("the first half").await;
    chat.says("[running: ").await;
    stop(&mut browser).await;
    chat.says("[run cancelled: ").await;
    chat.enter("/exit\n").await;
    assert_eq!(chat.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_that_comes_in_the_middle_of_an_answer_shows_it_once() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let mut browser = server.chat("browser", "vanilla_classic").await;
    let go_on = server.model.push_held("the first half", " and the rest");
    browser.send("Tell me").await;
    while browser.frame().await["method"] != "stream.snapshot" {}

    let mut chat = client.start(&["chat", "--session", &browser.session_id]);
    chat.prints("the first half").await;
    chat.says("[running: ").await;
    go_on.send(()).unwrap();
    chat.says("[run succeeded: ").await;
    chat.enter("/exit\n").await;
    let output = chat.end().await.output;
    assert!(output.contains("[user] Tell me"), "{output}");
    assert!(output.contains("the first half and the rest"), "{output}");
    assert_eq!(output.matches("the first half").count(), 1, "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_is_answered_once_in_the_terminal_or_in_the_browser() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    for place in ["terminal", "browser"] {
        let mut browser = server.chat(place, "vanilla_classic").await;
        server.model.push_call("write", json!({"path": "asked.txt", "content": "written"}));
        browser.send("Write it").await;
        let request = browser.events_until("permission.requested").await.pop().unwrap();
        let mut chat = client.start(&["chat", "--session", &browser.session_id]);
        chat.says("[approval: ").await;
        chat.says("[tool: write]").await;
        if place == "terminal" {
            chat.enter("/approve once\n").await;
            chat.says("[run succeeded: ").await;
        } else {
            browser.decide(&request["data"], "once").await;
            chat.says("[approval resolved: ").await;
            chat.enter("/approve reject\n").await;
            chat.says("No pending approval; answer ignored.").await;
        }
        chat.enter("/exit\n").await;
        assert_eq!(chat.end().await.code, Some(0));
        assert!(server.workspace(&browser).join("asked.txt").exists(), "{place}");

        let history = json!({"session_id": browser.session_id, "after_seq": "0", "limit": 500});
        let history = browser.call("session.events", history).await;
        let all = |kind: &str| -> Vec<&Value> {
            history["events"].as_array().unwrap().iter().filter(|event| event["type"] == kind).collect()
        };
        assert_eq!(all("input.enqueued").len(), 1, "the late answer became a question");
        let decisions = all("permission.resolved");
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0]["data"]["decision"], "once", "{decisions:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_goes_on_when_the_browser_gives_the_permission() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let mut browser = server.chat("browser", "vanilla_classic").await;
    server.model.push_call("write", json!({"path": "asked.txt", "content": "written"}));
    let mut run = client.start(&["run", "Write it", "--session", &browser.session_id]);
    let request = browser.events_until("permission.requested").await.pop().unwrap();
    run.says("[approval: ").await;
    browser.decide(&request["data"], "once").await;
    run.says("[approval resolved: ").await;
    let ran = run.end().await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    assert!(server.workspace(&browser).join("asked.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_text_goes_to_the_model() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let commands = "/help\n/settings appearance\n/settings nothing\n/approve reject\n/exit\n";
    let ended = client.run(&["chat", "--new"], commands).await;
    assert_eq!(ended.code, Some(0), "{}", ended.notices);
    for part in ["Chat commands:", "Appearance & Language (appearance)"] {
        assert!(ended.output.contains(part), "no {part:?}: {}", ended.output);
    }
    for part in ["Unknown settings section 'nothing'", "No pending approval; answer ignored."] {
        assert!(ended.notices.contains(part), "no {part:?}: {}", ended.notices);
    }
    assert!(server.model.take_requests().is_empty(), "a command went to the model");

    // These words answer a permission only after /approve.
    let ended = client.run(&["chat"], "1\nreject\nonce\n/exit\n").await;
    assert_eq!(ended.code, Some(0), "{}", ended.notices);
    for word in ["1", "reject", "once"] {
        assert!(ended.output.contains(&format!("[user] {word}\n")), "{word}: {}", ended.output);
    }
    assert_eq!(ended.output.matches("default-part1 default-part2").count(), 3, "{}", ended.output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_chat_works_in_the_given_directory_and_mentions_the_thinking_once() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let place = tempfile::tempdir().unwrap();
    let thought = |text: &str| ModelEvent::ReasoningDelta { text: text.to_owned() };
    let answer = ModelEvent::TextDelta { text: "the answer".to_owned() };
    let end = ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None };
    let events = vec![thought("a secret "), thought("thought"), answer, FakeModel::usage_event(), end];
    server.model.push_events(events, Duration::from_millis(45));
    let start = ["chat", "--new", "--cwd", place.path().to_str().unwrap()];
    let ended = client.run(&start, "Think about it\n/exit\n").await;
    assert_eq!(ended.code, Some(0), "{}", ended.notices);
    assert!(ended.output.contains("the answer") && !ended.output.contains("secret"), "{}", ended.output);
    assert_eq!(ended.notices.matches("[thinking]").count(), 1, "{}", ended.notices);

    let mut browser = server.connect("browser").await;
    let sessions = rpc_result(&mut browser, "list", "session.list", json!({})).await;
    let workspace = sessions["items"][0]["workspace_path"].as_str().unwrap();
    assert_eq!(std::fs::canonicalize(workspace).unwrap(), std::fs::canonicalize(place.path()).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_answer_in_the_history_is_shown_in_full() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let mut browser = server.chat("browser", "vanilla_classic").await;
    let long = "0123456789".repeat(4_500);
    server.model.push_text(&[&long]);
    browser.turn("Say a lot").await;
    let ended = client.run(&["chat", "--session", &browser.session_id], "/exit\n").await;
    assert_eq!(ended.code, Some(0), "{}", ended.notices);
    assert!(ended.output.contains(&long), "{} characters came", ended.output.len());
}

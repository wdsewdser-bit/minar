//! The interactive client without a terminal: its controller and what it draws, beside a browser.

use std::path::Path;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use harness_cli::client::tui::{
    model::{Session, State},
    render, Driver,
};
use harness_server::auth::{now_ms, Auth};
use ratatui::{backend::TestBackend, Terminal};
use serde_json::json;

use crate::support::{command, rpc_result, Chat, TestServer};

/// Only a hang takes this long.
const LIMIT: Duration = Duration::from_secs(60);
const CTRL_C: KeyEvent = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

/// The interactive client in this directory, and a browser in the session that it starts.
async fn open(server: &TestServer, directory: &Path) -> (Driver, Chat) {
    // Sets the preset of the server.
    server.chat("browser", "vanilla_classic").await;
    let (_, token) = Auth::new(server.store.clone()).login_local_cli(now_ms()).unwrap();
    let url = format!("http://127.0.0.1:{}", server.port);
    let mut tui = Driver::connect(&url, &token, directory.to_owned()).await.unwrap();
    let session = tui.new_session().await.unwrap();
    let browser = Chat::follow(server.connect("browser").await, &session, None).await;
    (tui, browser)
}

fn screen(state: &State) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal.draw(|frame| render::draw(frame, state)).unwrap();
    terminal.backend().to_string()
}

/// Takes in what the server sends, until this holds for the session on the screen.
async fn until(tui: &mut Driver, done: impl Fn(&Session) -> bool) {
    let changes = async {
        while !done(tui.state.current().unwrap()) {
            tui.receive().await.unwrap();
        }
    };
    let ended = tokio::time::timeout(LIMIT, changes).await.is_ok();
    assert!(ended, "the client waits for ever:\n{}", screen(&tui.state));
}

fn answered(session: &Session, answer: &str) -> bool {
    session.run.is_none()
        && session.rows.iter().any(|row| row.kind == "assistant" && row.finalized && row.text == answer)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_from_the_terminal_shows_up_in_the_browser_with_its_answer() {
    let server = TestServer::start(None).await;
    let directory = tempfile::tempdir().unwrap();
    let (mut tui, mut browser) = open(&server, directory.path()).await;
    tui.change("explicit_model", "fake/model-b").await.unwrap();
    tui.change("thinking", "low").await.unwrap();
    tui.state.input = "A question from the terminal".into();
    tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await.unwrap();
    until(&mut tui, |session| answered(session, "default-part1 default-part2")).await;
    let screen = screen(&tui.state);
    assert!(screen.contains("default-part1 default-part2") && screen.contains("model: model-b"), "{screen}");

    let turn = browser.finish("reject").await;
    assert_eq!(turn.all("input.enqueued")[0]["data"]["text"], "A question from the terminal");
    assert_eq!(turn.answer()["data"]["text"], "default-part1 default-part2");
    let request = server.model.take_requests().pop().unwrap();
    assert_eq!(request.model_id, "model-b");
    assert_eq!(serde_json::to_value(&request).unwrap()["thinking"], "low");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_and_the_browser_both_answer_permissions() {
    let server = TestServer::start(None).await;
    let directory = tempfile::tempdir().unwrap();
    let (mut tui, mut browser) = open(&server, directory.path()).await;
    for (file, decision) in [("terminal.txt", "once"), ("browser.txt", "reject")] {
        server.model.push_call("write", json!({"path": file, "content": "written"}));
        browser.send("Write it").await;
        until(&mut tui, |session| !session.approvals.is_empty()).await;
        let session = tui.state.current().unwrap();
        assert!(session.rows.iter().any(|row| row.kind == "tool"), "{}", screen(&tui.state));
        let request = browser.events_until("permission.requested").await.pop().unwrap();
        if file == "terminal.txt" {
            tui.approve(decision).await.unwrap();
        } else {
            browser.decide(&request["data"], decision).await;
        }
        let resolved = browser.events_until("permission.resolved").await.pop().unwrap();
        assert_eq!(resolved["data"]["decision"], decision);
        until(&mut tui, |session| session.approvals.is_empty() && session.run.is_none()).await;
        assert_eq!(directory.path().join(file).exists(), decision == "once", "{file}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_stops_the_turn_and_not_the_client_and_the_next_question_gets_its_turn() {
    let server = TestServer::start(None).await;
    let directory = tempfile::tempdir().unwrap();
    let (mut tui, mut browser) = open(&server, directory.path()).await;
    let _held = server.model.push_held("the first half", " and the rest");
    server.model.push_text(&["the second answer"]);
    browser.send("Work for long").await;
    // An interrupt that comes before the request leaves the answer to the next turn.
    let shown = |session: &Session| session.rows.iter().any(|row| row.text == "the first half");
    until(&mut tui, |session| session.run.is_some() && shown(session)).await;
    tui.send("Then this").await.unwrap();
    assert!(!tui.handle_key(CTRL_C).await.unwrap(), "the client ended");
    until(&mut tui, |session| answered(session, "the second answer")).await;

    // Another key begins the count again: only two presses in a row end the client.
    assert!(!tui.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)).await.unwrap());
    assert!(!tui.handle_key(CTRL_C).await.unwrap());
    assert!(tui.handle_key(CTRL_C).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_the_browser_starts_is_listed_at_once() {
    let server = TestServer::start(None).await;
    let directory = tempfile::tempdir().unwrap();
    let (mut tui, mut browser) = open(&server, directory.path()).await;
    let params = json!({"workspace_path": directory.path(), "title": "from the browser", "command": command()});
    let created = rpc_result(&mut browser.ws, "create", "session.create", params).await;
    let listed = async {
        while !tui.state.order.iter().any(|id| created["session_id"] == id.as_str()) {
            tui.receive().await.unwrap();
            tui.tick().await.unwrap();
        }
    };
    assert!(tokio::time::timeout(LIMIT, listed).await.is_ok(), "{}", screen(&tui.state));
}

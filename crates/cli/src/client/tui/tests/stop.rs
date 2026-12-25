//! Ctrl+C: it stops what runs in the session on the screen, and the second press ends the client.

use super::{alt, deliver, event, press, MockServer};
use crate::client::tui::{pending_stop::PendingStop, Driver};
use crossterm::event::KeyCode;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The run that starts with this input.
fn start_of(session: &str, input: &str, run: &str) -> Value {
    event(session, 1, "run.started", json!({"run_id": run, "input_ids": [input]}))
}

#[test]
fn a_queued_input_is_stopped_once_when_it_starts() {
    let mut pending = PendingStop::default();
    pending.sent("a", "input");
    assert!(pending.arm(Some("a")));
    assert_eq!(pending.on_event(&start_of("b", "input", "run-b")), None, "an event of another session");
    assert_eq!(pending.on_event(&start_of("a", "input", "run-1")), Some(("a".to_owned(), "run-1".to_owned())));
    assert_eq!(pending.on_event(&start_of("a", "input", "run-2")), None);
}

#[test]
fn a_stop_in_another_session_leaves_the_queued_input_alone() {
    let mut pending = PendingStop::default();
    pending.sent("a", "input");
    assert!(!pending.arm(Some("b")));
    assert_eq!(pending.on_event(&start_of("a", "input", "run")), None);
}

#[test]
fn a_stop_of_the_run_before_it_leaves_the_queued_input_alone() {
    let mut pending = PendingStop::default();
    pending.sent("a", "input");
    pending.forget("b");
    assert!(pending.arm(Some("a")), "the stop of a run in b forgot the input of a");
    pending.forget("a");
    assert_eq!(pending.on_event(&start_of("a", "input", "run")), None);
}

fn stopped(server: &MockServer) -> Vec<Value> {
    server.calls("turn.interrupt").into_iter().map(|call| json!([call["session_id"], call["run_id"]])).collect()
}

async fn start_run(driver: &mut Driver, session: &str, run: &str) {
    deliver(driver, event(session, 1, "run.started", json!({"run_id": run}))).await;
}

const SOON: Duration = Duration::from_millis(500);
const LATE: Duration = Duration::from_secs(3);

#[tokio::test]
async fn the_first_press_stops_the_run_and_a_second_one_soon_after_ends_the_client() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    start_run(&mut driver, "a", "run-a").await;
    let first = Instant::now();
    assert!(!driver.interrupt_at(first).await.unwrap());
    assert_eq!(stopped(&server), [json!(["a", "run-a"])]);
    let late = first + LATE;
    assert!(!driver.interrupt_at(late).await.unwrap(), "a press that comes late is a first one");
    assert!(!driver.exiting_by_interrupt);
    assert!(driver.interrupt_at(late + SOON).await.unwrap());
    assert!(driver.exiting_by_interrupt);
}

#[tokio::test]
async fn the_first_press_in_another_session_stops_its_run() {
    let server = MockServer::start(&["a", "b"]).await;
    let mut driver = server.driver().await;
    start_run(&mut driver, "a", "run-a").await;
    start_run(&mut driver, "b", "run-b").await;
    let first = Instant::now();
    assert!(!driver.interrupt_at(first).await.unwrap());
    deliver(&mut driver, event("a", 2, "run.finished", json!({"run_id": "run-a", "status": "cancelled"}))).await;
    press(&mut driver, [alt(KeyCode::Down)]).await;
    assert!(!driver.interrupt_at(first + SOON).await.unwrap());
    assert_eq!(stopped(&server), [json!(["a", "run-a"]), json!(["b", "run-b"])]);
}

#[tokio::test]
async fn a_session_that_is_deleted_takes_its_first_press_along() {
    let server = MockServer::start(&["a", "b"]).await;
    let mut driver = server.driver().await;
    start_run(&mut driver, "b", "run-b").await;
    let first = Instant::now();
    assert!(!driver.interrupt_at(first).await.unwrap());
    deliver(&mut driver, event("global", 1, "session.deleted", json!({"session_id": "a"}))).await;
    assert!(!driver.interrupt_at(first + SOON).await.unwrap());
    assert_eq!(stopped(&server), [json!(["b", "run-b"])]);
}

#[tokio::test]
async fn without_a_run_the_first_press_says_what_the_second_one_does() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let first = Instant::now();
    assert!(!driver.interrupt_at(first).await.unwrap());
    assert_eq!(driver.state.notice, "Nothing is running here; Ctrl+C again exits");
    assert!(driver.interrupt_at(first + SOON).await.unwrap());
    assert!(stopped(&server).is_empty());
}

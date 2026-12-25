//! Long messages: their events carry the start, the client reads the rest.

use super::{at_once, deliver, event, permission, MockServer};
use crate::client::tui::{model::Row, Driver};
use serde_json::{json, Value};

fn answer(driver: &Driver) -> &Row {
    driver.state.current().unwrap().rows.iter().find(|row| row.id == "m").unwrap()
}

/// An answer whose text and reasoning are both too long for the event.
fn long_answer() -> Value {
    let data = json!({
        "message_id": "m", "role": "assistant",
        "text": "The start...", "content_deferred": true,
        "reasoning": "思考开头", "reasoning_deferred": true
    });
    event("a", 1, "message.finalized", data)
}

#[tokio::test]
async fn the_whole_message_replaces_its_start() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    deliver(&mut driver, long_answer()).await;
    at_once(driver.receive()).await.unwrap();
    assert_eq!(answer(&driver).text, "The whole text.");
    assert_eq!(answer(&driver).reasoning, "第一段思考\n第二段完整思考");
    let calls = server.calls("message.content");
    let pages: Vec<_> = calls.iter().map(|call| (call["field"].as_str(), call["offset"].as_u64())).collect();
    assert_eq!(pages, [(None, Some(0)), (Some("reasoning"), Some(0)), (Some("reasoning"), Some(1))]);
}

#[tokio::test]
async fn the_start_stays_with_a_notice_when_the_rest_cannot_be_read() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    server.fail("message.content");
    deliver(&mut driver, long_answer()).await;
    at_once(driver.receive()).await.unwrap();
    assert_eq!(answer(&driver).text, "The start...");
    assert_eq!(answer(&driver).reasoning, "思考开头\n(long reasoning, only its start is shown)");
    assert!(driver.state.notice.contains("the full thinking could not be read"), "{}", driver.state.notice);
}

#[tokio::test]
async fn the_client_goes_on_while_a_long_message_is_read() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    server.hold("message.content");
    at_once(deliver(&mut driver, long_answer())).await;
    server.called("message.content").await;
    at_once(deliver(&mut driver, permission("a", 2, "p"))).await;
    assert!(driver.state.current().unwrap().approvals.contains_key("p"));
    assert_eq!(answer(&driver).text, "The start...");
    server.release();
    at_once(driver.receive()).await.unwrap();
    assert_eq!(answer(&driver).text, "The whole text.");
}

#[tokio::test]
async fn a_long_message_whose_event_comes_twice_is_read_once() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    deliver(&mut driver, long_answer()).await;
    deliver(&mut driver, long_answer()).await;
    at_once(driver.receive()).await.unwrap();
    assert_eq!(server.calls("message.content").len(), 3, "one page of text and two of reasoning");
}

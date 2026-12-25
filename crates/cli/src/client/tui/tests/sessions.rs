//! The list of the sessions, and which of them the client listens to.

use super::{alt, deliver, event, press, shown, type_text, MockServer};
use crossterm::event::KeyCode;
use serde_json::{json, Value};

fn subscribed(server: &MockServer) -> Vec<Value> {
    let calls = server.calls("event.subscribe");
    assert!(calls.iter().all(|call| call["include_global"] == true), "{calls:?}");
    calls.into_iter().map(|call| call["session_ids"].clone()).collect()
}

#[tokio::test]
async fn the_client_listens_to_the_session_on_the_screen_only() {
    let server = MockServer::start(&["a", "b", "c"]).await;
    let mut driver = server.driver().await;
    assert_eq!(subscribed(&server), [json!(["a"])]);
    press(&mut driver, [alt(KeyCode::Down)]).await;
    assert_eq!(shown(&driver), (Some("b"), ""));
    assert_eq!(subscribed(&server), [json!(["a"]), json!(["b"])]);
    assert!(!driver.state.synced);
    driver.receive().await.unwrap();
    assert!(driver.state.synced);
}

#[tokio::test]
async fn the_list_is_read_again_only_when_it_has_changed() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    assert_eq!(server.calls("session.list"), [json!({"limit": 100})]);
    for seq in 1..=20 {
        let part = json!({"message_id": "m", "kind": "text", "text": "x"});
        deliver(&mut driver, event("a", seq, "message.part", part)).await;
        driver.tick().await.unwrap();
    }
    assert_eq!(server.calls("session.list").len(), 1, "it asks again for every part of an answer");

    server.add_session("remote");
    let listed = json!({"session_id": "remote", "title": "Remote"});
    deliver(&mut driver, event("global", 1, "session.listed", listed)).await;
    assert_eq!(driver.state.order, ["remote", "a"], "a new session is shown at once");
    for _ in 0..2 {
        driver.tick().await.unwrap();
        assert_eq!(server.calls("session.list").len(), 2);
    }
}

#[tokio::test]
async fn a_session_that_is_deleted_goes_with_its_draft_and_the_next_one_is_shown() {
    let server = MockServer::start(&["a", "b"]).await;
    let mut driver = server.driver().await;
    type_text(&mut driver, "draft a").await;
    press(&mut driver, [alt(KeyCode::Down)]).await;
    type_text(&mut driver, "draft b").await;
    press(&mut driver, [alt(KeyCode::Up)]).await;
    assert_eq!(shown(&driver), (Some("a"), "draft a"));

    deliver(&mut driver, event("global", 1, "session.deleted", json!({"session_id": "a"}))).await;
    assert_eq!(shown(&driver), (Some("b"), "draft b"));
    assert_eq!(driver.state.order, ["b"]);
    assert!(!driver.state.sessions.contains_key("a") && !driver.state.drafts.contains_key("a"));
    assert_eq!(subscribed(&server).last(), Some(&json!(["b"])));

    deliver(&mut driver, event("global", 2, "session.deleted", json!({"session_id": "b"}))).await;
    assert_eq!(shown(&driver), (None, ""));
    assert!(driver.state.order.is_empty());
    assert_eq!(subscribed(&server).last(), Some(&json!([])));
}

//! The keys of a permission and of the lists of settings.

use super::{deliver, event, permission, picture, press, MockServer, State};
use crate::client::tui::{
    keys::{approval_key, ApprovalKey},
    Driver,
};
use crossterm::event::KeyCode;
use serde_json::json;

/// A client with a permission to answer.
fn asked() -> State {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    state.event(&permission("s", 1, "p1"));
    state
}

#[test]
fn a_digit_that_is_typed_as_a_request_comes_in_goes_to_the_input() {
    let mut state = asked();
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Pass);
    let image = picture(&state, 110, 24);
    assert!(
        image.contains("1 Allow once") && image.contains("Press Tab to answer") && image.contains("文档.md"),
        "{image}"
    );
}

#[test]
fn a_request_has_the_keys_from_tab_to_esc() {
    let mut state = asked();
    assert_eq!(approval_key(&mut state, KeyCode::Tab), ApprovalKey::Consumed);
    assert!(picture(&state, 110, 24).contains("Esc returns to the input"));
    assert_eq!(approval_key(&mut state, KeyCode::Char('x')), ApprovalKey::Consumed);
    assert_eq!(approval_key(&mut state, KeyCode::Esc), ApprovalKey::Consumed);
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Pass);
}

#[tokio::test]
async fn a_request_is_answered_once() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    deliver(&mut driver, permission("a", 1, "p1")).await;
    // The card stays until the server says that the request is resolved.
    press(&mut driver, [KeyCode::Tab, KeyCode::Char('2'), KeyCode::Char('2')]).await;
    let answers = server.calls("permission.reply");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!((&answers[0]["permission_id"], &answers[0]["decision"]), (&json!("p1"), &json!("always")));
    assert_eq!(driver.state.input, "2");
    assert_eq!(driver.state.current().unwrap().approvals.len(), 1);
}

#[test]
fn the_next_request_does_not_take_over_the_keys_of_the_last_one() {
    let mut state = asked();
    assert_eq!(approval_key(&mut state, KeyCode::Tab), ApprovalKey::Consumed);
    state.event(&event("s", 2, "permission.resolved", json!({"permission_id": "p1", "decision": "once"})));
    state.event(&permission("s", 3, "p2"));
    assert_eq!(approval_key(&mut state, KeyCode::Char('1')), ApprovalKey::Pass);
    assert!(!state.approval_focused());
}

fn chosen(driver: &Driver) -> Option<&str> {
    driver.state.chooser.as_ref().map(|list| list.items[list.selected].as_str())
}

#[tokio::test]
async fn f4_offers_every_level_of_thinking_and_goes_round() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    deliver(&mut driver, event("a", 1, "session.changed", json!({"patch": {"thinking": "persistent"}}))).await;
    press(&mut driver, [KeyCode::F(4)]).await;
    let list = driver.state.chooser.as_ref().unwrap();
    assert_eq!(list.items, ["off", "low", "medium", "high", "xhigh", "max", "persistent"]);
    assert_eq!(chosen(&driver), Some("persistent"));
    press(&mut driver, [KeyCode::F(4)]).await;
    assert_eq!(chosen(&driver), Some("off"));
    press(&mut driver, [KeyCode::F(4); 6]).await;
    assert_eq!(chosen(&driver), Some("persistent"));
}

#[tokio::test]
async fn enter_sends_the_value_that_was_chosen() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    deliver(&mut driver, event("a", 1, "session.changed", json!({"patch": {"thinking": "max"}}))).await;
    press(&mut driver, [KeyCode::F(4), KeyCode::Down, KeyCode::Enter]).await;
    assert_eq!(chosen(&driver), None);
    let updates = server.calls("session.update");
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!((&updates[0]["session_id"], &updates[0]["patch"]), (&json!("a"), &json!({"thinking": "persistent"})));
}

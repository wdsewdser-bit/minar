//! The text in the input, and the texts that wait in the other sessions.

use super::{alt, control, press, shown, type_text, MockServer, State};
use crossterm::event::KeyCode;
use serde_json::json;

#[tokio::test]
async fn the_keys_edit_text_with_characters_of_any_size() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    driver.state.insert_input("a中文\nabc");
    press(&mut driver, [KeyCode::Home, KeyCode::Left, KeyCode::Left, KeyCode::Delete]).await;
    assert_eq!(driver.state.input, "a中\nabc");
    press(&mut driver, [KeyCode::Right, KeyCode::End, KeyCode::Char('字'), KeyCode::Char('X')]).await;
    assert_eq!(driver.state.input, "a中\nabc字X");
    press(&mut driver, [KeyCode::Left, KeyCode::Backspace]).await;
    assert_eq!(driver.state.input, "a中\nabcX");
}

#[test]
fn every_kind_of_line_end_in_a_pasted_text_ends_a_line() {
    let mut state = State::default();
    state.paste("one\rtwo\r\nthree\nfour");
    assert_eq!((state.input.as_str(), state.input_cursor), ("one\ntwo\nthree\nfour", 18));
}

#[tokio::test]
async fn every_session_keeps_its_draft_and_the_cursor_in_it() {
    let server = MockServer::start(&["a", "b"]).await;
    let mut driver = server.driver().await;
    driver.state.insert_input("one\ntwo");
    press(&mut driver, [KeyCode::Home]).await;
    press(&mut driver, [alt(KeyCode::Down)]).await;
    assert_eq!(shown(&driver), (Some("b"), ""));
    press(&mut driver, [alt(KeyCode::Up)]).await;
    type_text(&mut driver, "字").await;
    assert_eq!(shown(&driver), (Some("a"), "one\n字two"));
}

#[tokio::test]
async fn a_draft_is_sent_to_its_own_session_only() {
    let server = MockServer::start(&["a", "b"]).await;
    let mut driver = server.driver().await;
    type_text(&mut driver, "draft a").await;
    press(&mut driver, [alt(KeyCode::Down), KeyCode::Enter.into()]).await;
    assert!(server.calls("turn.send").is_empty(), "the draft of a went to b");

    type_text(&mut driver, "draft b").await;
    press(&mut driver, [alt(KeyCode::Up)]).await;
    assert_eq!(shown(&driver), (Some("a"), "draft a"));
    press(&mut driver, [KeyCode::Enter]).await;
    assert_eq!(shown(&driver), (Some("a"), ""));
    let sent = server.calls("turn.send");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!((&sent[0]["session_id"], &sent[0]["content"][0]["text"]), (&json!("a"), &json!("draft a")));

    press(&mut driver, [alt(KeyCode::Down)]).await;
    assert_eq!(shown(&driver), (Some("b"), "draft b"));
}

#[tokio::test]
async fn a_text_that_cannot_be_sent_stays_in_the_input() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    server.fail("turn.send");
    type_text(&mut driver, "draft").await;
    assert!(driver.handle_key(KeyCode::Enter.into()).await.is_err());
    assert_eq!(shown(&driver), (Some("a"), "draft"));
}

#[tokio::test]
async fn a_new_session_begins_with_an_empty_input() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    type_text(&mut driver, "draft a").await;
    press(&mut driver, [control('n')]).await;
    assert_eq!(shown(&driver), (Some("new"), ""));
    press(&mut driver, [alt(KeyCode::Up)]).await;
    assert_eq!(shown(&driver), (Some("a"), "draft a"));
}

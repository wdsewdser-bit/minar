//! The text in the input, and the texts that wait in the other sessions.

use super::{alt, control, picture, press, shown, type_text, Driver, MockServer, State};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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

#[tokio::test]
async fn the_cursor_never_stops_inside_a_character() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let family = "👨\u{200d}👩\u{200d}👧";
    driver.state.insert_input(&format!("a{family}e\u{301}"));
    press(&mut driver, [KeyCode::Left, KeyCode::Left]).await;
    assert_eq!(driver.state.input_cursor, 1);
    press(&mut driver, [KeyCode::Right, KeyCode::Right, KeyCode::Backspace]).await;
    assert_eq!(driver.state.input, format!("a{family}"));
    press(&mut driver, [KeyCode::Left, KeyCode::Delete]).await;
    assert_eq!(driver.state.input, "a");
}

#[tokio::test]
async fn alt_gr_types_its_signs() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    press(&mut driver, ['@', '{', 'x'].map(|c| KeyEvent::new(KeyCode::Char(c), both))).await;
    assert_eq!(driver.state.input, "@{");
}

#[tokio::test]
async fn a_long_draft_is_broken_and_up_and_down_move_in_its_lines() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    driver.state.insert_input("one two three four five six seven eight nine ten 中文字\nlast");
    let image = picture(&driver.state, 36, 24);
    for line in ["│› one two three four five six", "│  seven eight nine ten 中文字", "│  last"] {
        assert!(image.contains(line), "missing {line}: {image}");
    }
    let before = |driver: &Driver| driver.state.input[..driver.state.input_cursor].to_owned();
    press(&mut driver, [KeyCode::Up]).await;
    assert!(before(&driver).ends_with("six seve"), "{}", before(&driver));
    press(&mut driver, [KeyCode::End, KeyCode::Up]).await;
    assert!(before(&driver).ends_with("five six"), "the end of a line above is its last word: {}", before(&driver));
    press(&mut driver, [KeyCode::Up, KeyCode::Down, KeyCode::Down, KeyCode::Down]).await;
    assert_eq!(before(&driver), driver.state.input);
}

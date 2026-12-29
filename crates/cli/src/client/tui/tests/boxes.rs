//! The boxes over the conversation: lists, the help, the card of a permission.

use super::{deliver, event, permission, picture, press, shown, type_text, MockServer, State};
use crate::client::tui::Driver;
use crossterm::event::KeyCode;
use serde_json::json;

fn answer(text: &str) -> State {
    let mut state = State { selected: Some("s".into()), connected: true, synced: true, ..Default::default() };
    state.event(&event("s", 1, "message.finalized", json!({"message_id": "a", "role": "assistant", "text": text})));
    state
}

#[test]
fn a_box_over_wide_characters_keeps_its_border() {
    for text in ["中".repeat(400), format!("a{}", "中".repeat(400))] {
        let mut state = answer(&text);
        state.help_open = true;
        let image = picture(&state, 89, 24);
        let inside: Vec<_> = image.lines().skip_while(|line| !line.contains('╭')).skip(1).collect();
        let last = inside.iter().position(|line| line.contains('╰')).unwrap();
        assert!(last > 10 && inside[..last].iter().all(|line| line.matches('│').count() == 2), "{image}");
    }
}

#[tokio::test]
async fn the_help_scrolls_to_its_last_key_in_the_smallest_terminal() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    press(&mut driver, [KeyCode::F(1)]).await;
    assert!(!picture(&driver.state, 36, 10).contains("This help"));
    press(&mut driver, [KeyCode::PageDown; 10]).await;
    let image = picture(&driver.state, 36, 10);
    assert!(image.contains("This help"), "{image}");
}

/// The items on the screen and the one that Enter takes.
fn list(driver: &Driver) -> (Vec<&str>, Option<&str>) {
    let choice = driver.state.chooser.as_ref().unwrap();
    let items = choice.matches().into_iter().map(|index| choice.items[index].as_str());
    (items.collect(), choice.value().map(String::as_str))
}

#[tokio::test]
async fn typing_filters_a_list_and_enter_takes_what_is_left() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    press(&mut driver, [KeyCode::F(4)]).await;
    type_text(&mut driver, "IGH").await;
    assert_eq!(list(&driver), (vec!["high", "xhigh"], Some("high")));
    press(&mut driver, [KeyCode::Down, KeyCode::Down]).await;
    assert_eq!(list(&driver).1, Some("xhigh"));
    type_text(&mut driver, "?").await;
    press(&mut driver, [KeyCode::Enter]).await;
    assert_eq!(list(&driver), (vec![], None), "nothing matches, so nothing is chosen");
    press(&mut driver, [KeyCode::Backspace, KeyCode::Enter]).await;
    assert_eq!(server.calls("session.update")[0]["patch"], json!({"thinking": "xhigh"}));
    assert_eq!(driver.state.input, "", "the filter does not go to the input");
}

#[tokio::test]
async fn f7_finds_a_session_where_the_side_is_hidden() {
    let server = MockServer::start(&["a", "b", "other"]).await;
    let mut driver = server.driver().await;
    let image = picture(&driver.state, 80, 24);
    assert!(!image.contains("Sessions") && image.contains("session 1 of 3"), "{image}");
    assert!(picture(&driver.state, 90, 24).contains("Sessions 3"));
    press(&mut driver, [KeyCode::F(7)]).await;
    type_text(&mut driver, "oth").await;
    press(&mut driver, [KeyCode::Enter]).await;
    assert_eq!(shown(&driver).0, Some("other"));
    assert_eq!(server.calls("event.subscribe").last().unwrap()["session_ids"], json!(["other"]));
}

#[tokio::test]
async fn the_keys_go_to_the_box_that_is_on_the_screen() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    press(&mut driver, [KeyCode::F(1)]).await;
    deliver(&mut driver, permission("a", 1, "p")).await;
    type_text(&mut driver, "x").await;
    assert_eq!(driver.state.input, "x", "the help is gone and takes no more keys");
    press(&mut driver, [KeyCode::F(1), KeyCode::Tab]).await;
    assert!(picture(&driver.state, 80, 24).contains("Keyboard shortcuts") && !driver.state.approval_focused());
    press(&mut driver, [KeyCode::Esc, KeyCode::Tab]).await;
    assert!(driver.state.approval_focused());
}

#[tokio::test]
async fn a_permission_shows_what_it_allows_to_the_last_line() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let preview: String = (1..=40).map(|line| format!("echo {line}.\n")).collect();
    let data = json!({"permission_id": "p", "action": "bash", "resources": ["echo 1."], "preview": preview});
    deliver(&mut driver, event("a", 1, "permission.requested", data)).await;
    for (width, height) in [(36, 10), (80, 24), (120, 40)] {
        let image = picture(&driver.state, width, height);
        assert!(image.contains("echo 1.") && !image.contains("echo 40."), "{image}");
        press(&mut driver, [KeyCode::Tab]).await;
        press(&mut driver, [KeyCode::PageDown; 6]).await;
        let image = picture(&driver.state, width, height);
        assert!(image.contains("echo 40.") && image.contains("3 "), "{image}");
        press(&mut driver, [KeyCode::Esc]).await;
    }
}

//! Tests of the full-screen client without its terminal, by topic.

use super::{model::State, render, Driver};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};
use serde_json::{json, Value};

mod boxes;
mod conversation;
mod drafts;
mod hydration;
mod keys;
mod screen;
mod server;
mod sessions;
mod stop;

pub(super) use server::{at_once, MockServer};

/// An event as the server sends it from this place of the log.
fn event(stream: &str, seq: u64, kind: &str, data: Value) -> Value {
    json!({"event_id": format!("{stream}-{seq}"), "stream_id": stream, "seq": seq.to_string(), "type": kind, "data": data})
}

fn permission(stream: &str, seq: u64, id: &str) -> Value {
    let data = json!({"permission_id": id, "action": "write", "resources": ["文档.md"]});
    event(stream, seq, "permission.requested", data)
}

/// The client gets this event.
async fn deliver(driver: &mut Driver, event: Value) {
    driver.apply(json!({"method": "event", "params": event})).await.unwrap();
}

pub(super) fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

pub(super) fn control(code: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(code), KeyModifiers::CONTROL)
}

/// Presses keys that end neither the client nor in an error.
pub(super) async fn press<K: Into<KeyEvent>>(driver: &mut Driver, keys: impl IntoIterator<Item = K>) {
    for key in keys {
        let key = key.into();
        assert!(!driver.handle_key(key).await.unwrap(), "{key:?} ended the client");
    }
}

pub(super) async fn type_text(driver: &mut Driver, text: &str) {
    press(driver, text.chars().map(KeyCode::Char)).await;
}

/// The session on the screen and the text in its input.
pub(super) fn shown(driver: &Driver) -> (Option<&str>, &str) {
    (driver.state.selected.as_deref(), &driver.state.input)
}

/// What the client draws on a terminal of this size.
fn picture(state: &State, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| render::draw(frame, state)).unwrap();
    let line = |y| {
        let mut line = String::new();
        let mut x = 0;
        while x < width {
            let symbol = terminal.backend().buffer()[(x, y)].symbol();
            line.push_str(symbol);
            // The cell behind a wide character is empty.
            x += u16::try_from(ratatui::text::Span::raw(symbol).width().max(1)).unwrap();
        }
        line.trim_end().to_owned()
    };
    (0..height).map(line).collect::<Vec<_>>().join("\n")
}

//! What the client draws.

use super::{event, permission, picture, press, Driver, MockServer, State};
use crate::client::{
    settings::{SettingsSection, SettingsSnapshot},
    tui::model::SettingsOverlay,
};
use crossterm::event::KeyCode;
use serde_json::json;

/// The client in the middle of an answer that used a tool.
fn answering() -> State {
    let mut state = State {
        connected: true,
        selected: Some("s".into()),
        input: "请检查实现".into(),
        notice: "Ready".into(),
        synced: true,
        ..Default::default()
    };
    state.directory(&json!({"items": [
        {"session_id": "s", "title": "中文会话", "model": "mock", "baseline_tier": "med"},
        {"session_id": "other", "title": "第二会话"}
    ]}));
    state.event(&event("s", 1, "input.enqueued", json!({"message_id": "u", "text": "你好 Harness"})));
    let run = json!({"run_id": "r", "model": "mock", "thinking": "high", "tier": "med"});
    state.event(&event("s", 2, "run.started", run));
    let live = |text: &str| json!({"session_id": "s", "message_id": "a", "text": text, "reasoning": "这里是思考摘要"});
    state.live(&live("正在检查代码。"));
    state.event(&event("s", 3, "tool.state", json!({"call_id": "c", "name": "read", "state": "running"})));
    state.live(&live("正在检查代码。检查完成。"));
    state
}

#[test]
fn the_screen_shows_the_conversation_the_settings_and_the_connection() {
    let mut state = answering();
    let image = picture(&state, 110, 24);
    for text in [
        "中文会话",
        "第二会话",
        "你好 Harness",
        "正在检查代码。",
        "⠋ read",
        "检查完成。",
        "F2 shows it",
        "mock",
        "thinking high",
        "tier med",
        "Working",
        "请检查实现",
    ] {
        assert!(image.contains(text), "missing {text}: {image}");
    }
    assert!(!image.contains("这里是思考摘要"), "{image}");
    state.show_thinking = true;
    assert!(picture(&state, 110, 24).contains("这里是思考摘要"));
}

#[test]
fn a_terminal_of_any_size_can_be_drawn() {
    let mut state = answering();
    state.input = "中文".repeat(100);
    for (width, height) in [(1, 1), (35, 9), (36, 10), (50, 12), (200, 60)] {
        picture(&state, width, height);
    }
}

#[test]
fn a_notice_of_the_server_is_not_shown_as_a_message_of_the_user() {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    let notice = |id: &str, text: &str| json!({"message_id": id, "role": "system_notification", "text": text});
    state.event(&event("s", 1, "input.enqueued", notice("n1", "Background exec succeeded (exit 0)")));
    state.event(&event("s", 2, "message.finalized", notice("n2", "Scheduled check complete")));
    let image = picture(&state, 110, 24);
    assert_eq!(image.matches("◇ ").count(), 2, "{image}");
    assert!(image.contains("Background exec succeeded") && image.contains("Scheduled check complete"), "{image}");
    assert!(!image.contains("▌ "), "{image}");
}

#[test]
fn a_permission_is_asked_for_once_and_until_any_client_answers() {
    let mut state = answering();
    let request = permission("s", 4, "p");
    state.event(&request);
    state.event(&request);
    assert_eq!(state.current().unwrap().approvals.len(), 1);
    assert!(picture(&state, 110, 24).contains("1 Allow once"));
    state.event(&event("s", 5, "permission.resolved", json!({"permission_id": "p", "decision": "once"})));
    assert!(state.current().unwrap().approvals.is_empty());
    assert!(!picture(&state, 110, 24).contains("1 Allow once"));
}

#[test]
fn the_help_and_the_settings_never_hide_a_permission() {
    let mut snapshot = SettingsSnapshot::default();
    snapshot.features = Some(Ok(json!({"active_preset": "balanced", "features": {"soft_gate": true}})));
    let settings = SettingsOverlay { section_idx: 0, snapshot };
    for (help_open, settings, texts) in
        [(true, None, ["Keyboard shortcuts", "F6"]), (false, Some(settings), ["Settings (read-only)", "balanced"])]
    {
        let mut state = State { help_open, settings, ..answering() };
        let image = picture(&state, 110, 30);
        assert!(texts.iter().all(|text| image.contains(text)), "{image}");
        state.event(&permission("s", 4, "p"));
        let image = picture(&state, 110, 30);
        assert!(image.contains("Permission needed") && image.contains("1 Allow once"), "{image}");
    }
}

#[tokio::test]
async fn the_sections_of_the_settings_go_round_and_scroll_to_their_last_line() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let section = |driver: &Driver| driver.state.settings.as_ref().unwrap().current_section();
    press(&mut driver, [KeyCode::F(6)]).await;
    // In a narrow terminal the lines are broken, so there are more of them than in the text.
    for (width, height) in [(110, 30), (36, 12)] {
        assert_eq!((section(&driver), driver.state.box_scroll), (SettingsSection::All, 0));
        assert!(!picture(&driver.state, width, height).contains("the server."), "nothing to scroll");
        press(&mut driver, [KeyCode::PageDown; 20]).await;
        let image = picture(&driver.state, width, height);
        assert!(image.contains("the server."), "{image}");
        press(&mut driver, [KeyCode::Up]).await;
        assert_ne!(picture(&driver.state, width, height), image, "the first key back does nothing");
        press(&mut driver, [KeyCode::Right]).await;
        assert_eq!((section(&driver), driver.state.box_scroll), (SettingsSection::Features, 0));
        press(&mut driver, [KeyCode::Left; 2]).await;
        assert_eq!(section(&driver), SettingsSection::Appearance);
        press(&mut driver, [KeyCode::Tab]).await;
    }
}

#[test]
fn a_short_conversation_does_not_scroll() {
    let mut state = answering();
    picture(&state, 110, 24);
    state.scroll_up(100);
    assert_eq!(state.scroll, 0);
}

#[test]
fn page_up_ends_at_the_first_row_and_page_down_moves_at_once() {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    for turn in 0..15 {
        let question = json!({"message_id": format!("u-{turn}"), "text": format!("Question {turn}")});
        state.event(&event("s", turn * 2 + 1, "input.enqueued", question));
        let answer = json!({"message_id": format!("a-{turn}"), "role": "assistant", "text": format!("Answer {turn}")});
        state.event(&event("s", turn * 2 + 2, "message.finalized", answer));
    }
    let image = picture(&state, 100, 24);
    assert!(image.contains("Answer 14") && !image.contains("Question 0"), "{image}");
    for _ in 0..50 {
        state.scroll_up(5);
    }
    let image = picture(&state, 100, 24);
    assert!(image.contains("Question 0") && image.contains("Answer 0"), "the start cannot be reached:\n{image}");

    let top = state.scroll;
    state.scroll_up(5);
    assert_eq!(state.scroll, top, "it scrolls on above the first row");
    state.scroll_down(5);
    assert_eq!(state.scroll, top - 5);
}

#[test]
fn an_answer_that_grows_does_not_move_the_lines_that_are_read() {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    let live = |lines: u32| {
        let text: String = (0..lines).map(|line| format!("line {line}\n")).collect();
        json!({"session_id": "s", "message_id": "a", "text": text})
    };
    state.live(&live(60));
    picture(&state, 80, 24);
    state.scroll_up(20);
    state.hold_view();
    let conversation = |state: &State| picture(state, 80, 24).lines().skip(2).take(17).collect::<Vec<_>>().join("\n");
    let before = conversation(&state);
    assert!(before.contains("line 30"), "{before}");
    state.live(&live(75));
    state.event(&event("s", 9, "input.enqueued", json!({"message_id": "u", "text": "more"})));
    state.hold_view();
    assert_eq!(conversation(&state), before);
    state.scroll_down(1000);
    state.hold_view();
    assert!(conversation(&state).contains("more"), "the end follows the answer again");
}

#[test]
fn tabs_keep_their_indent() {
    let mut state = answering();
    state.live(&json!({"session_id": "s", "message_id": "b", "text": "```\nif x {\n\treturn\n}\n```"}));
    state.input = "a\tb".into();
    state.input_cursor = state.input.len();
    let image = picture(&state, 110, 30);
    assert!(image.contains("│     return") && image.contains("› a    b"), "{image}");
}

#[test]
fn a_tool_shows_what_it_does_and_how_it_went() {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    let tool = |state: &str, more: serde_json::Value| {
        let mut data = json!({"call_id": state, "name": "bash", "state": state});
        data.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        data
    };
    state.event(&event("s", 1, "run.started", json!({"run_id": "r"})));
    let start = json!({"call_id": "completed", "name": "bash", "state": "running", "command_summary": "cargo test"});
    state.event(&event("s", 2, "tool.state", start));
    for (seq, data) in [
        tool("completed", json!({})),
        tool("failed", json!({"error": "\nexit code 1\nmore"})),
        tool("cancelled", json!({})),
        tool("running", json!({})),
    ]
    .into_iter()
    .enumerate()
    {
        state.event(&event("s", 3 + seq as u64, "tool.state", data));
    }
    let image = picture(&state, 80, 24);
    for text in ["✓ bash  cargo test", "✗ bash\n     exit code 1\n", "– bash", "⠋ bash"] {
        assert!(image.contains(text), "missing {text}: {image}");
    }
    state.event(&event("s", 9, "run.finished", json!({"run_id": "r", "status": "cancelled"})));
    assert!(!picture(&state, 80, 24).contains("⠋"), "nothing works any more");
}

#[test]
fn a_turn_that_does_not_succeed_says_why() {
    let cases = [
        ("failed", "PROVIDER_DOWN", "✗ The turn failed: PROVIDER_DOWN"),
        ("failed", "needs_human: Which file?", "The model needs your help: Which file?"),
        ("cancelled", "cancelled", "– Stopped"),
        ("succeeded", "quota_paused", "Paused until the quota is back"),
        ("succeeded", "truncated", "cut off at the output limit"),
    ];
    for (status, reason, text) in cases {
        let mut state = answering();
        let end = |status: &str, reason: &str| json!({"run_id": "r", "status": status, "reason": reason});
        state.event(&event("s", 4, "run.finished", end(status, reason)));
        let image = picture(&state, 110, 24);
        assert!(image.contains(text), "missing {text}: {image}");
        let context = json!({"reason": "revert", "through_seq": "4", "active_message_ids": ["u", "a"]});
        state.event(&event("s", 5, "context.activated", context));
        assert!(picture(&state, 110, 24).contains(text), "a later revert took it away");
    }
    for (status, reason) in [("succeeded", "succeeded"), ("cancelled", "user_steered")] {
        let mut state = answering();
        state.event(&event("s", 4, "run.finished", json!({"run_id": "r", "status": status, "reason": reason})));
        assert!(!state.current().unwrap().rows.iter().any(|row| row.kind == "outcome"), "{status} {reason}");
    }
}

#[tokio::test]
async fn a_notice_goes_when_it_was_read_and_stays_while_the_connection_is_lost() {
    let server = MockServer::start(&["a"]).await;
    let mut driver = server.driver().await;
    let start = std::time::Instant::now();
    let after = |seconds| start + std::time::Duration::from_secs(seconds);
    driver.state.notice = "one".into();
    driver.expire_notice(start);
    driver.expire_notice(after(9));
    driver.state.notice = "two".into();
    driver.expire_notice(after(10));
    driver.expire_notice(after(19));
    assert_eq!(driver.state.notice, "two", "the time of the first one does not count");
    driver.state.connected = false;
    driver.expire_notice(after(60));
    assert_eq!(driver.state.notice, "two");
    driver.state.connected = true;
    driver.expire_notice(after(60));
    assert_eq!(driver.state.notice, "");
}

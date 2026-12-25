//! What the client draws.

use super::{event, permission, picture, State};
use crate::client::{
    settings::{SettingsSection, SettingsSnapshot},
    tui::model::SettingsOverlay,
};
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
        "Assistant",
        "正在检查代码。",
        "[tool] read",
        "检查完成。",
        "thinking collapsed",
        "model: mock",
        "thinking: high",
        "tier: med",
        "connected",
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
    assert_eq!(image.matches("[System]").count(), 2, "{image}");
    assert!(image.contains("Background exec succeeded") && image.contains("Scheduled check complete"), "{image}");
    assert!(!image.contains("You"), "{image}");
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
    let settings = SettingsOverlay { section_idx: 0, scroll: 0, snapshot };
    for (help_open, settings, texts) in
        [(true, None, ["Keyboard Shortcuts", "F6"]), (false, Some(settings), ["Settings (Read-only)", "balanced"])]
    {
        let mut state = State { help_open, settings, ..answering() };
        let image = picture(&state, 110, 30);
        assert!(texts.iter().all(|text| image.contains(text)), "{image}");
        state.event(&permission("s", 4, "p"));
        let image = picture(&state, 110, 30);
        assert!(image.contains("Permission approval") && image.contains("1 Allow once"), "{image}");
    }
}

#[test]
fn the_sections_of_the_settings_go_round_and_scroll_to_their_last_line() {
    let mut overlay = SettingsOverlay { section_idx: 0, scroll: 0, snapshot: SettingsSnapshot::default() };
    let last = overlay.snapshot.to_text(SettingsSection::All).lines().count() - 1;
    overlay.scroll_down(u16::MAX);
    assert_eq!(usize::from(overlay.scroll), last);
    overlay.next_section();
    assert_eq!((overlay.current_section(), overlay.scroll), (SettingsSection::Features, 0));
    overlay.prev_section();
    assert_eq!(overlay.current_section(), SettingsSection::All);
    overlay.prev_section();
    assert_ne!(overlay.current_section(), SettingsSection::All);
    overlay.next_section();
    assert_eq!(overlay.current_section(), SettingsSection::All);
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

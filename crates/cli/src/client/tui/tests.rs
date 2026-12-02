use super::*;
use ratatui::{backend::TestBackend, Terminal};
fn fixture() -> State {
    let mut state = State {
        connected: true,
        selected: Some("s".into()),
        input: "请检查实现".into(),
        notice: "Ready".into(),
        synced: true,
        ..Default::default()
    };
    state.directory(&json!({"items":[{"session_id":"s","title":"中文会话","model":"mock","baseline_tier":"med"},{"session_id":"other","title":"第二会话"}]}));
    for (event_id, kind, data) in [
        (
            "1",
            "input.enqueued",
            json!({"message_id":"u","text":"你好 Harness"}),
        ),
        (
            "2",
            "run.started",
            json!({"run_id":"r","model":"mock","thinking":"high","tier":"med"}),
        ),
    ] {
        state.event(&json!({"event_id":event_id,"stream_id":"s","type":kind,"data":data}));
    }
    state.live(&json!({"session_id":"s","message_id":"a","text":"正在检查代码。","reasoning":"这里是思考摘要"}));
    state.event(&json!({"event_id":"3","stream_id":"s","type":"tool.state","data":{"call_id":"c","name":"read","state":"running"}}));
    state.live(&json!({"session_id":"s","message_id":"a","text":"正在检查代码。检查完成。","reasoning":"这里是思考摘要"}));
    state
}
fn snapshot(state: &State, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| render::draw(f, state)).unwrap();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            let mut x = 0;
            while x < width {
                let symbol = terminal.backend().buffer()[(x, y)].symbol();
                line.push_str(symbol);
                x += ratatui::text::Span::raw(symbol).width().max(1) as u16;
            }
            line.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[test]
fn chinese_layout_tool_chronology_and_resize() {
    let mut state = fixture();
    let image = snapshot(&state, 110, 24);
    println!("{image}");
    for text in [
        "中文会话",
        "Assistant",
        "[tool] read",
        "thinking collapsed",
        "model: mock",
        "thinking: high",
        "tier: med",
        "connected",
    ] {
        assert!(image.contains(text), "missing {text}: {image}");
    }
    let rows = &state.current().unwrap().rows;
    assert_eq!(
        rows.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant"]
    );
    let session = state.current().unwrap();
    assert_eq!(session.rows[1].text, "正在检查代码。");
    assert_eq!(session.rows[3].text, "检查完成。");
    state.show_thinking = true;
    assert!(snapshot(&state, 110, 24).contains("这里是思考摘要"));
    state.input = "中文".repeat(100);
    for (w, h) in [(1, 1), (35, 9), (36, 10), (50, 12), (200, 60)] {
        let _ = snapshot(&state, w, h);
    }
}
#[test]
fn baseline_dedup_and_cross_client_approval_resolution() {
    let mut state = fixture();
    let request = json!({"event_id":"4","stream_id":"s","type":"permission.requested","data":{"permission_id":"p","action":"write","resources":["文档.md"]}});
    state.event(&request);
    state.event(&request);
    assert_eq!(state.current().unwrap().approvals.len(), 1);
    assert!(snapshot(&state, 110, 24).contains("1 Allow once"));
    state.event(&json!({"event_id":"5","stream_id":"s","type":"permission.resolved","data":{"permission_id":"p","decision":"once"}}));
    assert!(state.current().unwrap().approvals.is_empty());
    assert!(!snapshot(&state, 110, 24).contains("1 Allow once"));
}

#[test]
fn help_and_settings_overlays_and_approval_priority() {
    let mut state = fixture();

    // Help overlay renders keyboard shortcuts
    state.help_open = true;
    let help_img = snapshot(&state, 110, 30);
    assert!(help_img.contains("Keyboard Shortcuts"), "{help_img}");
    assert!(help_img.contains("F6"), "{help_img}");

    // Settings overlay renders sections and sanitized content
    state.help_open = false;
    let mut snap = super::super::settings::SettingsSnapshot::default();
    snap.features = Some(super::super::settings::RpcResult::Ok(
        json!({"active_preset":"balanced","features":{"soft_gate":true}}),
    ));
    snap.mcp = Some(super::super::settings::RpcResult::Ok(
        super::super::settings::sanitize_mcp(&json!({
            "config":{"servers":{"demo":{"enabled":true,"url":"https://u:p@h.local/mcp?k=1","env":{"SECRET":"plain"}}}}
        })),
    ));
    let mut overlay = super::model::SettingsOverlay {
        section_idx: 0,
        scroll: 0,
        snapshot: snap,
    };
    state.settings = Some(overlay.clone());
    let settings_img = snapshot(&state, 110, 30);
    assert!(settings_img.contains("Settings (Read-only)"), "{settings_img}");
    assert!(settings_img.contains("balanced"), "{settings_img}");
    assert!(!settings_img.contains("plain"), "secret must be masked: {settings_img}");

    // Switch section
    overlay.next_section();
    assert_eq!(overlay.current_section(), super::super::settings::SettingsSection::Features);
    overlay.prev_section();
    assert_eq!(overlay.current_section(), super::super::settings::SettingsSection::All);

    // Approval must never be hidden by open help or settings overlay
    state.event(&json!({
        "event_id": "99",
        "stream_id": "s",
        "type": "permission.requested",
        "data": {"permission_id": "p99", "action": "write", "resources": ["secret.txt"]}
    }));
    let approval_img = snapshot(&state, 110, 30);
    assert!(approval_img.contains("Permission approval"), "{approval_img}");
    assert!(approval_img.contains("1 Allow once"), "{approval_img}");
}

#[test]
fn settings_scroll_stops_at_last_line() {
    let mut overlay = super::model::SettingsOverlay {
        section_idx: 0,
        scroll: 0,
        snapshot: Default::default(),
    };
    let last = overlay.snapshot.to_text(overlay.current_section()).lines().count() - 1;
    overlay.scroll_down(u16::MAX);
    assert_eq!(usize::from(overlay.scroll), last);
    overlay.next_section();
    assert_eq!(overlay.scroll, 0);
}

fn start_of(session: &str, input: &str, run: &str) -> Value {
    json!({"stream_id":session,"type":"run.started","data":{"run_id":run,"input_ids":[input]}})
}

#[test]
fn stop_pressed_in_another_session_leaves_the_queued_input_alone() {
    let mut pending = super::model::PendingStop::default();
    pending.sent("a", "input-a");
    // The user moved to session B, which has no run, and pressed Ctrl+C there.
    assert!(!pending.arm(Some("b")));
    assert_eq!(pending.on_event(&start_of("a", "input-a", "run-a")), None);

    // Pressed in the session that holds the queued input, the same key stops it on start.
    pending.sent("a", "input-a2");
    assert!(pending.arm(Some("a")));
    assert_eq!(pending.on_event(&start_of("b", "input-a2", "run-b")), None, "another session's event");
    assert_eq!(
        pending.on_event(&start_of("a", "input-a2", "run-a2")),
        Some(("a".to_owned(), "run-a2".to_owned()))
    );
    assert_eq!(pending.on_event(&start_of("a", "input-a2", "run-a3")), None, "one stop per input");

    // Interrupting B's current run does not drop the input queued in A.
    pending.sent("a", "input-a3");
    pending.forget("b");
    assert!(pending.arm(Some("a")));
    pending.forget("a");
    assert_eq!(pending.on_event(&start_of("a", "input-a3", "run-a4")), None);
}

#[test]
fn approval_takes_keys_only_after_tab_focuses_it() {
    let mut state = fixture();
    state.input.clear();
    let request = |id: &str| json!({"event_id":format!("req-{id}"),"stream_id":"s","type":"permission.requested","data":{"permission_id":id,"action":"write","resources":["a.txt"]}});
    state.event(&request("p1"));
    // A digit typed as the request arrives belongs to the input.
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Pass);
    let unfocused = snapshot(&state, 110, 24);
    assert!(unfocused.contains("1 Allow once") && unfocused.contains("Press Tab to answer"), "{unfocused}");

    assert_eq!(approval_key(&mut state, KeyCode::Tab), ApprovalKey::Consumed);
    assert!(snapshot(&state, 110, 24).contains("Esc returns to the input"));
    assert_eq!(approval_key(&mut state, KeyCode::Char('x')), ApprovalKey::Consumed);
    assert_eq!(approval_key(&mut state, KeyCode::Esc), ApprovalKey::Consumed);
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Pass);

    assert_eq!(approval_key(&mut state, KeyCode::Tab), ApprovalKey::Consumed);
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Decide("always"));
    // The answer is sent once; the card stays until the server resolves it.
    assert_eq!(approval_key(&mut state, KeyCode::Char('2')), ApprovalKey::Pass);

    // Focus belongs to one card: the next request does not inherit it.
    assert_eq!(approval_key(&mut state, KeyCode::Tab), ApprovalKey::Consumed);
    state.event(&json!({"event_id":"res-p1","stream_id":"s","type":"permission.resolved","data":{"permission_id":"p1","decision":"once"}}));
    state.event(&request("p2"));
    assert_eq!(approval_key(&mut state, KeyCode::Char('1')), ApprovalKey::Pass);
    assert!(!state.approval_focused());
}

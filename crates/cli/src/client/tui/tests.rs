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

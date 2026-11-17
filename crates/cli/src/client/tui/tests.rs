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

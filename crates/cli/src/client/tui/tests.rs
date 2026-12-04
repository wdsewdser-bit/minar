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

#[derive(Default)]
struct MockRpcState {
    sent_turns: Vec<(String, String)>,
    interrupts: Vec<(String, String)>,
    content_calls: Vec<Value>,
    fail_turn_send: bool,
    fail_reasoning_content: bool,
    next_session_num: usize,
    sessions: Vec<String>,
}

async fn spawn_mock_rpc(
    initial_sessions: Vec<String>,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<MockRpcState>>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shared = std::sync::Arc::new(std::sync::Mutex::new(MockRpcState {
        sessions: initial_sessions,
        ..Default::default()
    }));
    let server_state = shared.clone();

    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let ws = tokio_tungstenite::accept_hdr_async(stream, |_req: &Request, mut resp: Response| {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
            Ok(resp)
        })
        .await
        .unwrap();
        let (mut sink, mut rx) = ws.split();
        while let Some(Ok(Message::Text(raw))) = rx.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap_or("");
            let params = &req["params"];
            let reply = match method {
                "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"epoch-1"}}),
                "session.list" => {
                    let items: Vec<Value> = server_state
                        .lock()
                        .unwrap()
                        .sessions
                        .iter()
                        .map(|sid| json!({"session_id":sid,"title":sid,"model":"mock","baseline_tier":"med"}))
                        .collect();
                    json!({"jsonrpc":"2.0","id":id,"result":{"items":items}})
                }
                "event.subscribe" => {
                    sink.send(Message::Text(
                        json!({"jsonrpc":"2.0","id":id,"result":{}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    sink.send(Message::Text(
                        json!({"jsonrpc":"2.0","method":"subscription.synced","params":{}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    continue;
                }
                "session.create" => {
                    let mut st = server_state.lock().unwrap();
                    st.next_session_num += 1;
                    let sid = format!("new-{}", st.next_session_num);
                    st.sessions.push(sid.clone());
                    json!({"jsonrpc":"2.0","id":id,"result":{"session_id":sid}})
                }
                "session.get" => {
                    json!({"jsonrpc":"2.0","id":id,"result":{"session_id":params["session_id"],"view_revision":1}})
                }
                "turn.send" => {
                    let mut st = server_state.lock().unwrap();
                    if st.fail_turn_send {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"send failed"}})
                    } else {
                        let sid = params["session_id"].as_str().unwrap_or("").to_owned();
                        let text = params["content"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        st.sent_turns.push((sid, text));
                        json!({"jsonrpc":"2.0","id":id,"result":{"input_id":"in-1"}})
                    }
                }
                "turn.interrupt" => {
                    let mut st = server_state.lock().unwrap();
                    let sid = params["session_id"].as_str().unwrap_or("").to_owned();
                    let run = params["run_id"].as_str().unwrap_or("").to_owned();
                    st.interrupts.push((sid, run));
                    json!({"jsonrpc":"2.0","id":id,"result":{}})
                }
                "message.content" => {
                    let mut st = server_state.lock().unwrap();
                    st.content_calls.push(params.clone());
                    if st.fail_reasoning_content && params["field"] == "reasoning" {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"read failed"}})
                    } else if params["field"] == "reasoning" {
                        let offset = params["offset"].as_u64().unwrap_or(0);
                        if offset == 0 {
                            json!({"jsonrpc":"2.0","id":id,"result":{"text":"第一段思考
","next_offset":1}})
                        } else {
                            json!({"jsonrpc":"2.0","id":id,"result":{"text":"第二段完整思考","next_offset":null}})
                        }
                    } else {
                        json!({"jsonrpc":"2.0","id":id,"result":{"text":"full text","next_offset":null}})
                    }
                }
                _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
            };
            sink.send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });
    (format!("http://{addr}"), shared, handle)
}

#[tokio::test]
async fn input_edits_multibyte_text_and_preserves_cursor_per_session() {
    let (url, _, server) = spawn_mock_rpc(vec!["a".into(), "b".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap()).await.unwrap();
    driver.state.insert_input("a中文\nabc");
    for code in [KeyCode::Home, KeyCode::Left, KeyCode::Left, KeyCode::Delete, KeyCode::Right, KeyCode::End, KeyCode::Char('X')] {
        driver.handle_key(KeyEvent::new(code, KeyModifiers::NONE)).await.unwrap();
    }
    assert_eq!(driver.state.input, "a中\nabcX");
    driver.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)).await.unwrap();
    driver.state.switch_selected(Some("b".into()));
    driver.state.switch_selected(Some("a".into()));
    driver.state.insert_input("字");
    assert_eq!(driver.state.input, "a中\n字abcX");
    server.abort();
}

#[tokio::test]
async fn draft_is_isolated_per_session_across_switches_new_and_send_failure() {
    let (url, shared, server) = spawn_mock_rpc(vec!["a".into(), "b".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("a"));

    // Type draft in A, switch to B with Alt+Down, press Enter -> must NOT send A's draft to B.
    for ch in "draft A".chars() {
        driver
            .handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    assert_eq!(driver.state.input, "draft A");

    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("b"));
    assert_eq!(driver.state.input, "");

    driver
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(shared.lock().unwrap().sent_turns.is_empty());

    // Type draft in B, switch back to A -> A's draft is restored and sent to A.
    for ch in "draft B".chars() {
        driver
            .handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    driver
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("a"));
    assert_eq!(driver.state.input, "draft A");

    driver
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(driver.state.input, "");
    assert_eq!(
        shared.lock().unwrap().sent_turns,
        vec![("a".to_owned(), "draft A".to_owned())]
    );

    // Switch back to B -> B's draft is intact; if send fails, draft remains in B.
    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.input, "draft B");
    shared.lock().unwrap().fail_turn_send = true;
    assert!(driver
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .is_err());
    assert_eq!(driver.state.input, "draft B");

    // Ctrl+N creates a new session with empty input while keeping B's draft.
    driver
        .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("new-1"));
    assert_eq!(driver.state.input, "");
    driver
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("b"));
    assert_eq!(driver.state.input, "draft B");

    drop(driver);
    server.abort();
}

#[tokio::test]
async fn ctrl_c_exit_confirmation_is_session_scoped_and_time_windowed() {
    let (url, shared, server) = spawn_mock_rpc(vec!["a".into(), "b".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();

    // Both A and B have active runs.
    driver.state.event(&json!({
        "event_id": "e1", "stream_id": "a", "type": "run.started",
        "data": {"run_id": "run-a", "model": "mock", "thinking": "high", "tier": "med"}
    }));
    driver.state.event(&json!({
        "event_id": "e2", "stream_id": "b", "type": "run.started",
        "data": {"run_id": "run-b", "model": "mock", "thinking": "high", "tier": "med"}
    }));

    let t0 = Instant::now();
    // Ctrl+C on A stops run-a, does not exit.
    assert!(!driver.interrupt_at(t0).await.unwrap());
    assert_eq!(
        shared.lock().unwrap().interrupts,
        vec![("a".to_owned(), "run-a".to_owned())]
    );

    // Even after A finishes and switching to B after 1.5s, first Ctrl+C on B must stop B, not exit.
    driver.state.event(&json!({
        "event_id": "e3", "stream_id": "a", "type": "run.finished",
        "data": {"run_id": "run-a", "status": "cancelled"}
    }));
    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("b"));
    let t1 = t0 + Duration::from_millis(1500);
    assert!(!driver.interrupt_at(t1).await.unwrap());
    assert_eq!(
        shared.lock().unwrap().interrupts,
        vec![
            ("a".to_owned(), "run-a".to_owned()),
            ("b".to_owned(), "run-b".to_owned()),
        ]
    );

    // Waiting beyond the confirmation window expires the exit arm.
    let t2 = t1 + Duration::from_secs(3);
    assert!(!driver.interrupt_at(t2).await.unwrap());

    // Pressing Ctrl+C again within the window in the same session exits with 130.
    let t3 = t2 + Duration::from_millis(500);
    assert!(driver.interrupt_at(t3).await.unwrap());
    assert!(driver.exiting_by_interrupt);

    // Also verify idle session semantics: first Ctrl+C warns, second within window exits.
    driver.exiting_by_interrupt = false;
    driver
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("a"));
    assert!(!driver.interrupt_at(t3).await.unwrap());
    assert!(driver.state.notice.contains("Nothing is running here"));
    assert!(driver.interrupt_at(t3 + Duration::from_millis(300)).await.unwrap());
    assert!(driver.exiting_by_interrupt);

    drop(driver);
    server.abort();
}

#[tokio::test]
async fn reasoning_deferred_hydrates_full_text_and_falls_back_to_preview_notice() {
    let (url, shared, server) = spawn_mock_rpc(vec!["a".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();

    // 1. Successful hydration fetches paginated field="reasoning".
    let mut ev1 = json!({
        "event_id": "fin-1",
        "stream_id": "a",
        "type": "message.finalized",
        "data": {
            "message_id": "m1",
            "role": "assistant",
            "text": "最终回答",
            "reasoning": "截断预览...",
            "reasoning_deferred": true
        }
    });
    driver.hydrate(&mut ev1).await;
    driver.state.event(&ev1);
    let row1 = driver
        .state
        .sessions
        .get("a")
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m1")
        .unwrap();
    assert_eq!(row1.reasoning, "第一段思考
第二段完整思考");
    let calls = shared.lock().unwrap().content_calls.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["field"], "reasoning");
    assert_eq!(calls[0]["offset"], 0);
    assert_eq!(calls[1]["offset"], 1);

    // 2. Failed hydration keeps preview and appends truncation notice line.
    shared.lock().unwrap().fail_reasoning_content = true;
    let mut ev2 = json!({
        "event_id": "fin-2",
        "stream_id": "a",
        "type": "message.finalized",
        "data": {
            "message_id": "m2",
            "role": "assistant",
            "text": "最终回答2",
            "reasoning": "思考开头预览",
            "reasoning_deferred": true
        }
    });
    driver.hydrate(&mut ev2).await;
    driver.state.event(&ev2);
    let row2 = driver
        .state
        .sessions
        .get("a")
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m2")
        .unwrap();
    assert_eq!(
        row2.reasoning,
        "思考开头预览
（思考内容过长，仅显示开头）"
    );

    drop(driver);
    server.abort();
}

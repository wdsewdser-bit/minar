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
    subscribes: Vec<Value>,
    list_calls: Vec<Value>,
    updates: Vec<Value>,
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
                    let mut st = server_state.lock().unwrap();
                    st.list_calls.push(params.clone());
                    let items: Vec<Value> = st
                        .sessions
                        .iter()
                        .map(|sid| json!({"session_id":sid,"title":sid,"model":"mock","baseline_tier":"med"}))
                        .collect();
                    json!({"jsonrpc":"2.0","id":id,"result":{"items":items}})
                }
                "event.subscribe" => {
                    server_state.lock().unwrap().subscribes.push(params.clone());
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
                "session.update" => {
                    server_state.lock().unwrap().updates.push(params.clone());
                    json!({"jsonrpc":"2.0","id":id,"result":{"seq":"2"}})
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

#[tokio::test]
async fn subscribes_only_to_active_session_unsubscribes_on_switch_and_avoids_polling_storm() {
    let sessions: Vec<String> = (0..20).map(|i| format!("s{i}")).collect();
    let (url, shared, server) = spawn_mock_rpc(sessions).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();

    // Receive initial subscription.synced.
    driver.receive().await.unwrap();
    assert!(driver.state.synced);

    {
        let st = shared.lock().unwrap();
        assert_eq!(st.list_calls.len(), 1);
        assert!(
            st.list_calls[0]["limit"].as_u64().unwrap_or(999) <= 100,
            "must not request 500 sessions: {:?}",
            st.list_calls[0]
        );
        assert_eq!(st.subscribes.len(), 1);
        assert_eq!(st.subscribes[0]["session_ids"], json!(["s0"]));
        assert_eq!(st.subscribes[0]["include_global"], json!(true));
    }

    // Streaming/turn/tool events must NOT trigger session.list polling on tick().
    for i in 0..20 {
        driver
            .apply(json!({
                "method": "event",
                "params": {
                    "event_id": format!("ev-{i}"),
                    "stream_id": "s0",
                    "seq": (i + 1).to_string(),
                    "type": "message.part",
                    "data": {"message_id": "m1", "kind": "text", "text": "x"}
                }
            }))
            .await
            .unwrap();
        driver.tick().await.unwrap();
    }
    assert_eq!(
        shared.lock().unwrap().list_calls.len(),
        1,
        "non-directory events must not trigger session.list polling"
    );

    // Switching active session unsubscribes s0 and subscribes ONLY to s1.
    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("s1"));
    {
        let st = shared.lock().unwrap();
        assert_eq!(st.subscribes.len(), 2);
        assert_eq!(st.subscribes[1]["session_ids"], json!(["s1"]));
        assert_eq!(st.subscribes[1]["include_global"], json!(true));
    }
    driver.receive().await.unwrap();
    assert!(driver.state.synced);

    // Global session.listed adds the new session immediately and triggers one on-demand refresh.
    shared.lock().unwrap().sessions.insert(0, "s_remote".into());
    driver
        .apply(json!({
            "method": "event",
            "params": {
                "event_id": "ev-listed",
                "stream_id": "global",
                "type": "session.listed",
                "data": {"session_id": "s_remote", "title": "Remote"}
            }
        }))
        .await
        .unwrap();
    assert!(driver.state.order.iter().any(|id| id == "s_remote"));
    driver.tick().await.unwrap();
    assert_eq!(shared.lock().unwrap().list_calls.len(), 2);
    // Subsequent ticks without directory changes do not poll again.
    driver.tick().await.unwrap();
    assert_eq!(shared.lock().unwrap().list_calls.len(), 2);

    drop(driver);
    server.abort();
}

#[tokio::test]
async fn deduplicates_before_hydration_and_never_blocks_events_loop_on_slow_hydration() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        Message,
    };

    let release_hydration = Arc::new(Notify::new());
    let release_srv = release_hydration.clone();
    let hydration_started = Arc::new(Notify::new());
    let started_srv = hydration_started.clone();
    let content_calls: Arc<Mutex<Vec<Value>>> = Arc::default();
    let calls_srv = content_calls.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_hdr_async(stream, |_req: &Request, mut resp: Response| {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
            Ok(resp)
        })
        .await
        .unwrap();
        let (mut sink, mut rx) = ws.split();
        let mut held_content: Vec<(Value, String)> = Vec::new();
        let mut released = false;
        loop {
            tokio::select! {
                _ = release_srv.notified(), if !released => {
                    released = true;
                    for (req_id, field) in held_content.drain(..) {
                        let text = if field == "reasoning" {
                            "full hydrated reasoning"
                        } else {
                            "full hydrated text"
                        };
                        let reply = json!({"jsonrpc":"2.0","id":req_id,"result":{"text":text,"next_offset":null}});
                        sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    }
                }
                frame = rx.next() => {
                    let Some(Ok(Message::Text(raw))) = frame else { break };
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");
                    let params = &req["params"];
                    match method {
                        "initialize" => {
                            sink.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}}).to_string().into())).await.unwrap();
                        }
                        "session.list" => {
                            sink.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"result":{"items":[{"session_id":"a","title":"A","model":"mock","baseline_tier":"med"}]}}).to_string().into())).await.unwrap();
                        }
                        "event.subscribe" => {
                            sink.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"result":{}}).to_string().into())).await.unwrap();
                            sink.send(Message::Text(json!({"jsonrpc":"2.0","method":"subscription.synced","params":{}}).to_string().into())).await.unwrap();
                        }
                        "message.content" => {
                            calls_srv.lock().unwrap().push(params.clone());
                            let field = params["field"].as_str().unwrap_or("text").to_owned();
                            started_srv.notify_waiters();
                            if released {
                                let text = if field == "reasoning" {
                                    "full hydrated reasoning"
                                } else {
                                    "full hydrated text"
                                };
                                let reply = json!({"jsonrpc":"2.0","id":id,"result":{"text":text,"next_offset":null}});
                                sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                            } else {
                                held_content.push((id, field));
                            }
                        }
                        _ => {
                            sink.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"result":{}}).to_string().into())).await.unwrap();
                        }
                    }
                }
            }
        }
    });

    let mut driver = Driver::connect(&format!("http://{addr}"), "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();
    driver.receive().await.unwrap(); // subscription.synced

    let deferred_notification = json!({
        "method": "event",
        "params": {
            "event_id": "evt-deferred-1",
            "stream_id": "a",
            "seq": "5",
            "type": "message.finalized",
            "data": {
                "message_id": "m-def",
                "role": "assistant",
                "text": "preview...",
                "content_deferred": true,
                "reasoning": "think preview...",
                "reasoning_deferred": true
            }
        }
    });

    // Must return immediately without awaiting the blocked message.content RPC.
    tokio::time::timeout(Duration::from_millis(300), driver.apply(deferred_notification.clone()))
        .await
        .expect("apply() must not block on async hydration")
        .unwrap();

    // Duplicate event must be skipped BEFORE spawning a second hydration.
    driver.apply(deferred_notification).await.unwrap();

    // Wait until the background hydration request hits the server (and stays blocked there).
    tokio::time::timeout(Duration::from_secs(2), hydration_started.notified())
        .await
        .unwrap();

    // While hydration is STILL blocked on the server, subsequent events MUST process immediately!
    driver
        .apply(json!({
            "method": "event",
            "params": {
                "event_id": "evt-perm-1",
                "stream_id": "a",
                "seq": "6",
                "type": "permission.requested",
                "data": {"permission_id": "p1", "action": "write", "resources": ["x.rs"]}
            }
        }))
        .await
        .unwrap();
    assert!(driver.state.current().unwrap().approvals.contains_key("p1"));

    // Preview is visible while hydration is in flight.
    let preview_row = driver
        .state
        .current()
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m-def")
        .unwrap();
    assert_eq!(preview_row.text, "preview...");

    // Release hydration and receive the asynchronous hydration update.
    release_hydration.notify_one();
    tokio::time::timeout(Duration::from_secs(2), driver.receive())
        .await
        .unwrap()
        .unwrap();

    let hydrated_row = driver
        .state
        .current()
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m-def")
        .unwrap();
    assert_eq!(hydrated_row.text, "full hydrated text");
    assert_eq!(hydrated_row.reasoning, "full hydrated reasoning");

    // Only 2 message.content calls total (1 text + 1 reasoning) — duplicate event triggered 0!
    assert_eq!(content_calls.lock().unwrap().len(), 2);

    drop(driver);
    server.abort();
}

#[test]
fn message_part_interleaves_with_tools_deduplicates_with_live_and_scales_linearly() {
    let mut state = State {
        selected: Some("s".into()),
        connected: true,
        ..Default::default()
    };

    // Part A: baseline replay via message.part + tool.state + message.finalized.
    state.event(&json!({
        "event_id": "p1", "stream_id": "s", "seq": "1", "type": "input.enqueued",
        "data": {"message_id": "u1", "text": "inspect file"}
    }));
    state.event(&json!({
        "event_id": "p2", "stream_id": "s", "seq": "2", "type": "message.part",
        "data": {"message_id": "m1", "step_id": "st1", "kind": "reasoning", "text": "Thinking step 1."}
    }));
    state.event(&json!({
        "event_id": "p3", "stream_id": "s", "seq": "3", "type": "message.part",
        "data": {"message_id": "m1", "step_id": "st1", "kind": "text", "text": "Opening file."}
    }));
    state.event(&json!({
        "event_id": "p4", "stream_id": "s", "seq": "4", "type": "tool.state",
        "data": {"call_id": "c1", "name": "read", "state": "succeeded"}
    }));
    state.event(&json!({
        "event_id": "p5", "stream_id": "s", "seq": "5", "type": "message.part",
        "data": {"message_id": "m1", "step_id": "st2", "kind": "text", "text": "All good."}
    }));
    state.event(&json!({
        "event_id": "p6", "stream_id": "s", "seq": "6", "type": "message.finalized",
        "data": {
            "message_id": "m1",
            "role": "assistant",
            "text": "Opening file.\nAll good.",
            "reasoning": "Thinking step 1."
        }
    }));

    let rows = &state.current().unwrap().rows;
    assert_eq!(
        rows.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(rows[1].text, "Opening file.");
    assert_eq!(rows[1].reasoning, "Thinking step 1.");
    assert_eq!(rows[3].text, "All good.");
    assert!(rows[1].finalized && rows[3].finalized);

    // Part B: live stream.snapshot / live_delta + overlapping durable message.part must NOT duplicate!
    let mut blocks = LiveBlocks::default();
    blocks.snapshot(&json!({
        "session_id": "s",
        "message_id": "m2",
        "rev": "1",
        "text": "Hello ",
        "reasoning": "R1 "
    }));
    state.live(&json!({
        "session_id": "s",
        "message_id": "m2",
        "text": "Hello ",
        "reasoning": "R1 "
    }));
    let applied = blocks
        .delta_applied(&json!({
            "session_id": "s",
            "message_id": "m2",
            "base_rev": "1",
            "rev": "2",
            "text": {"append": "world"},
            "reasoning": {"append": "R2"}
        }))
        .unwrap();
    state.live_delta(
        &applied.block.session_id,
        &applied.block.message_id,
        applied.prev_text_len,
        &applied.block.text[applied.prev_text_len..],
        &applied.block.text,
        applied.prev_reasoning_len,
        &applied.block.reasoning[applied.prev_reasoning_len..],
        &applied.block.reasoning,
    );
    // Overlapping durable parts arrive after live deltas: must be no-op.
    state.event(&json!({
        "event_id": "p7", "stream_id": "s", "seq": "7", "type": "message.part",
        "data": {"message_id": "m2", "step_id": "st1", "kind": "text", "text": "Hello "}
    }));
    state.event(&json!({
        "event_id": "p8", "stream_id": "s", "seq": "8", "type": "message.part",
        "data": {"message_id": "m2", "step_id": "st1", "kind": "text", "text": "world"}
    }));
    state.event(&json!({
        "event_id": "p9", "stream_id": "s", "seq": "9", "type": "message.part",
        "data": {"message_id": "m2", "step_id": "st1", "kind": "reasoning", "text": "R1 R2"}
    }));
    let m2 = state
        .current()
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m2")
        .unwrap();
    assert_eq!(m2.text, "Hello world");
    assert_eq!(m2.reasoning, "R1 R2");

    // Part C: linear accumulation over 2,000 incremental deltas without O(L^2) cloning.
    let mut accumulated = String::new();
    for _ in 0..2000 {
        let prev_len = accumulated.len();
        let chunk = "abcd1234";
        accumulated.push_str(chunk);
        state.live_delta("s", "m3", prev_len, chunk, &accumulated, 0, "", "");
    }
    let m3 = state
        .current()
        .unwrap()
        .rows
        .iter()
        .find(|r| r.id == "m3")
        .unwrap();
    assert_eq!(m3.text.len(), 2000 * 8);
    assert_eq!(m3.text, accumulated);
}

#[test]
fn page_up_clamps_scroll_debt_and_page_down_responds_immediately() {
    // 1. Short conversation fitting inside viewport: PageUp must clamp to 0.
    let mut short = fixture();
    let _ = snapshot(&short, 110, 24);
    for _ in 0..20 {
        short.scroll_up(5);
    }
    assert_eq!(short.scroll, 0, "short history must not accumulate scroll debt");

    // 2. Taller conversation: repeated PageUp clamps to exact max_scroll, and one PageDown moves immediately.
    let mut tall = State {
        connected: true,
        selected: Some("s".into()),
        ..Default::default()
    };
    tall.directory(&json!({"items":[{"session_id":"s","title":"Long"}]}));
    for i in 0..15 {
        tall.event(&json!({
            "event_id": format!("u-{i}"),
            "stream_id": "s",
            "seq": (i * 2 + 1).to_string(),
            "type": "input.enqueued",
            "data": {"message_id": format!("u-{i}"), "text": format!("Question {i}")}
        }));
        tall.event(&json!({
            "event_id": format!("a-{i}"),
            "stream_id": "s",
            "seq": (i * 2 + 2).to_string(),
            "type": "message.finalized",
            "data": {"message_id": format!("a-{i}"), "role": "assistant", "text": format!("Answer {i}")}
        }));
    }
    let _ = snapshot(&tall, 100, 24);
    for _ in 0..50 {
        tall.scroll_up(5);
    }
    let top_scroll = tall.scroll;
    assert!(top_scroll > 0 && top_scroll < 200, "unexpected clamped top_scroll={top_scroll}");

    // Another 20 PageUp presses must NOT add any scroll debt beyond top_scroll.
    for _ in 0..20 {
        tall.scroll_up(5);
    }
    assert_eq!(tall.scroll, top_scroll);

    // One PageDown must scroll immediately without burning off phantom debt.
    tall.scroll_down(5);
    assert_eq!(tall.scroll, top_scroll.saturating_sub(5));
}

#[test]
fn context_activated_handles_revert_undo_revert_handoff_and_squash() {
    let mut state = State {
        selected: Some("s".into()),
        connected: true,
        ..Default::default()
    };
    for (id, seq, kind, data) in [
        ("e1", "2", "input.enqueued", json!({"message_id": "u1", "text": "turn 1"})),
        ("e2", "3", "message.finalized", json!({"message_id": "a1", "role": "assistant", "text": "reply 1"})),
        ("e3", "4", "input.enqueued", json!({"message_id": "u2", "text": "turn 2"})),
        ("e4", "5", "tool.state", json!({"call_id": "c2", "name": "bash", "state": "succeeded"})),
        ("e5", "6", "message.finalized", json!({"message_id": "a2", "role": "assistant", "text": "reply 2"})),
    ] {
        state.event(&json!({"event_id": id, "stream_id": "s", "seq": seq, "type": kind, "data": data}));
    }
    assert_eq!(state.current().unwrap().rows.len(), 5);

    // Revert to turn 1: removes u2, tool:c2, a2.
    state.event(&json!({
        "event_id": "e6",
        "stream_id": "s",
        "seq": "7",
        "type": "context.activated",
        "data": {
            "reason": "revert",
            "through_seq": "3",
            "active_message_ids": ["u1", "a1"]
        }
    }));
    assert_eq!(
        state
            .current()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec!["u1", "a1"]
    );

    // Undo revert reactivates u2, tool:c2, a2 in order.
    state.event(&json!({
        "event_id": "e7",
        "stream_id": "s",
        "seq": "8",
        "operation_id": "undo:op1",
        "type": "context.activated",
        "data": {
            "reason": "revert",
            "through_seq": "6",
            "active_message_ids": ["u1", "a1", "u2", "a2"]
        }
    }));
    assert_eq!(
        state
            .current()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec!["u1", "a1", "u2", "tool:c2", "a2"]
    );

    // Skeletal handoff keeps all visible history on screen.
    state.event(&json!({
        "event_id": "e8",
        "stream_id": "s",
        "seq": "9",
        "type": "context.activated",
        "data": {
            "reason": "skeletal_handoff",
            "active_message_ids": ["a2"]
        }
    }));
    assert_eq!(state.current().unwrap().rows.len(), 5);

    // Rewind squash preserves human user prompts alongside active messages.
    state.event(&json!({
        "event_id": "e9",
        "stream_id": "s",
        "seq": "10",
        "type": "context.activated",
        "data": {
            "reason": "rewind_squash",
            "through_seq": "6",
            "active_message_ids": ["a2"]
        }
    }));
    let ids: Vec<&str> = state
        .current()
        .unwrap()
        .rows
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert!(ids.contains(&"u1") && ids.contains(&"u2") && ids.contains(&"a2"), "{ids:?}");
}

#[tokio::test]
async fn session_deleted_removes_session_clears_deleted_draft_and_resubscribes() {
    let (url, shared, server) = spawn_mock_rpc(vec!["a".into(), "b".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();
    driver.receive().await.unwrap();

    driver.state.insert_input("draft A");
    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    driver.receive().await.unwrap();
    driver.state.insert_input("draft B");
    driver
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT))
        .await
        .unwrap();
    driver.receive().await.unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("a"));
    assert_eq!(driver.state.input, "draft A");

    // Global session.deleted removes "a", drops "draft A", switches to "b" with "draft B",
    // and re-subscribes ONLY to "b".
    driver
        .apply(json!({
            "method": "event",
            "params": {
                "event_id": "del-a",
                "stream_id": "global",
                "type": "session.deleted",
                "data": {"session_id": "a"}
            }
        }))
        .await
        .unwrap();

    assert!(!driver.state.sessions.contains_key("a"));
    assert!(!driver.state.drafts.contains_key("a"));
    assert_eq!(driver.state.order, vec!["b"]);
    assert_eq!(driver.state.selected.as_deref(), Some("b"));
    assert_eq!(driver.state.input, "draft B");
    assert_eq!(
        shared.lock().unwrap().subscribes.last().unwrap()["session_ids"],
        json!(["b"])
    );

    // Deleting the last session clears selection & input and unsubscribes all sessions.
    driver
        .apply(json!({
            "method": "event",
            "params": {
                "event_id": "del-b",
                "stream_id": "global",
                "type": "session.deleted",
                "data": {"session_id": "b"}
            }
        }))
        .await
        .unwrap();
    assert!(driver.state.order.is_empty());
    assert_eq!(driver.state.selected, None);
    assert_eq!(driver.state.input, "");
    assert_eq!(
        shared.lock().unwrap().subscribes.last().unwrap()["session_ids"],
        json!([])
    );

    drop(driver);
    server.abort();
}

#[test]
fn system_notification_renders_with_system_label_not_you() {
    let mut state = State {
        connected: true,
        selected: Some("s".into()),
        synced: true,
        ..Default::default()
    };
    state.directory(&json!({"items":[{"session_id":"s","title":"SysTest","model":"mock","baseline_tier":"med"}]}));
    state.event(&json!({
        "event_id": "sn-1",
        "stream_id": "s",
        "seq": "1",
        "type": "input.enqueued",
        "data": {
            "message_id": "n1",
            "role": "system_notification",
            "text": "Background exec succeeded (exit 0)"
        }
    }));
    state.event(&json!({
        "event_id": "sn-2",
        "stream_id": "s",
        "seq": "2",
        "type": "message.finalized",
        "data": {
            "message_id": "n2",
            "role": "system_notification",
            "text": "Scheduled check complete"
        }
    }));

    let rows = &state.current().unwrap().rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, "system_notification");
    assert_eq!(rows[1].kind, "system_notification");

    let img = snapshot(&state, 110, 24);
    assert!(img.contains("[System]"), "must render [System] label:\n{img}");
    assert!(
        img.contains("Background exec succeeded"),
        "missing notification body:\n{img}"
    );
    assert!(
        !img.contains("You"),
        "system_notification must NEVER be rendered as You:\n{img}"
    );
}

#[tokio::test]
async fn f4_thinking_chooser_supports_and_cycles_persistent() {
    let (url, shared, server) = spawn_mock_rpc(vec!["a".into()]).await;
    let mut driver = Driver::connect(&url, "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();
    driver.receive().await.unwrap();

    // Session already on "persistent" thinking.
    driver.state.event(&json!({
        "event_id": "chg-1",
        "stream_id": "a",
        "type": "session.changed",
        "data": {"patch": {"thinking": "persistent"}}
    }));

    // Opening F4 must include "persistent" and pre-select it (not drop it).
    driver
        .handle_key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE))
        .await
        .unwrap();
    let chooser = driver.state.chooser.as_ref().unwrap();
    let values: Vec<&str> = chooser.items.iter().map(|(_, v)| v.as_str()).collect();
    assert_eq!(
        values,
        vec!["off", "low", "medium", "high", "xhigh", "max", "persistent"]
    );
    assert_eq!(chooser.items[chooser.selected].1, "persistent");

    // Pressing F4 cycles cleanly from persistent -> off -> ... -> persistent.
    driver
        .handle_key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        driver.state.chooser.as_ref().unwrap().items
            [driver.state.chooser.as_ref().unwrap().selected]
            .1,
        "off"
    );
    for _ in 0..6 {
        driver
            .handle_key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    assert_eq!(
        driver.state.chooser.as_ref().unwrap().items
            [driver.state.chooser.as_ref().unwrap().selected]
            .1,
        "persistent"
    );

    // Pressing Enter submits thinking="persistent" to session.update.
    driver
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(driver.state.chooser.is_none());
    let updates = shared.lock().unwrap().updates.clone();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["patch"]["thinking"], "persistent");

    drop(driver);
    server.abort();
}

#[tokio::test]
async fn preserves_composer_drafts_and_cursor_across_ws_disconnect_and_reconnect() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        Message,
    };

    let drop_first = Arc::new(Notify::new());
    let drop_srv = drop_first.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for conn_idx in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |_req: &Request, mut resp: Response| {
                    resp.headers_mut()
                        .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            loop {
                tokio::select! {
                    _ = drop_srv.notified(), if conn_idx == 0 => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    frame = rx.next() => {
                        let Some(Ok(Message::Text(raw))) = frame else { break };
                        let req: Value = serde_json::from_str(&raw).unwrap();
                        let id = req["id"].clone();
                        let reply = match req["method"].as_str().unwrap_or("") {
                            "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}}),
                            "session.list" => json!({
                                "jsonrpc":"2.0","id":id,"result":{
                                    "items":[
                                        {"session_id":"a","title":"A","model":"mock","baseline_tier":"med"},
                                        {"session_id":"b","title":"B","model":"mock","baseline_tier":"med"}
                                    ]
                                }
                            }),
                            "event.subscribe" => {
                                sink.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"result":{}}).to_string().into())).await.unwrap();
                                sink.send(Message::Text(json!({"jsonrpc":"2.0","method":"subscription.synced","params":{}}).to_string().into())).await.unwrap();
                                continue;
                            }
                            _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                        };
                        sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    }
                }
            }
        }
    });

    let mut driver = Driver::connect(&format!("http://{addr}"), "tok", std::env::current_dir().unwrap())
        .await
        .unwrap();
    driver.receive().await.unwrap(); // initial subscription.synced

    // Compose drafts in both sessions and position cursor in the middle of session A's draft.
    driver.state.insert_input("hello world");
    for _ in 0..5 {
        driver.state.move_input_left();
    }
    assert_eq!(driver.state.input_cursor, 6);

    driver
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .await
        .unwrap();
    driver.receive().await.unwrap();
    driver.state.insert_input("draft for b");

    driver
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT))
        .await
        .unwrap();
    driver.receive().await.unwrap();
    assert_eq!(driver.state.selected.as_deref(), Some("a"));
    assert_eq!(driver.state.input, "hello world");
    assert_eq!(driver.state.input_cursor, 6);

    // Force server disconnect; receive() reconnects to the second connection.
    drop_first.notify_one();
    tokio::time::timeout(Duration::from_secs(5), driver.receive())
        .await
        .unwrap()
        .unwrap();

    assert!(driver.state.connected);
    assert_eq!(driver.state.selected.as_deref(), Some("a"));
    assert_eq!(driver.state.input, "hello world");
    assert_eq!(driver.state.input_cursor, 6);

    // Background session B's draft also survived reconnect.
    driver.state.switch_selected(Some("b".into()));
    assert_eq!(driver.state.input, "draft for b");

    drop(driver);
    server.abort();
}

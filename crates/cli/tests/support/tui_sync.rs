// Same TUI controller and renderer as the interactive binary, connected to a real temporary serve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_real_serve_bidirectional_browser_flow() {
    use harness_cli::client::tui::{render, Driver};
    use ratatui::{backend::TestBackend, Terminal};
    let mut f = Fixture::start();
    f.setup().await;
    assert_eq!(f.cli(&["sessions"], "").0, 0);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&f.token).unwrap()).unwrap();
    let mut web = TestRpc::browser(&f).await;
    web.baseline(&[], true).await;
    let mut tui = Driver::connect(
        &f.url,
        saved["token"].as_str().unwrap(),
        f.dir.path().to_path_buf(),
    )
    .await
    .unwrap();
    let id = tui.new_session().await.unwrap();
    let listed = web.until("event", Some("session.listed")).await;
    assert_eq!(listed["params"]["data"]["session_id"], id);
    web.baseline(&[&id], true).await;
    tui.change("explicit_model", "cli-fixture/cli-mock")
        .await
        .unwrap();
    tui.change("thinking", "off").await.unwrap();
    tui.change("baseline_tier", "low").await.unwrap();
    tui.state.input = "OUTPUT_TEST from TUI".into();
    tui.handle_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tui.receive().await.unwrap();
            if tui.state.current().is_some_and(|s| {
                s.rows.iter().any(|r| {
                    r.kind == "assistant" && r.finalized && r.text.contains("hello from mock")
                }) && s.run.is_none()
            }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let mut web_saw_input = false;
    let mut web_saw_reply = false;
    loop {
        let event = web.notification().await;
        web_saw_input |= event["params"]["type"] == "input.enqueued"
            && event["params"]["data"]["text"] == "OUTPUT_TEST from TUI";
        web_saw_reply |= event["params"]["type"] == "message.finalized"
            && event["params"]["data"]["role"] == "assistant"
            && event["params"]["data"]["text"] == "hello from mock";
        if event["params"]["type"] == "run.finished" {
            break;
        }
    }
    assert!(web_saw_input && web_saw_reply);
    let mut terminal = Terminal::new(TestBackend::new(100, 22)).unwrap();
    terminal
        .draw(|frame| render::draw(frame, &tui.state))
        .unwrap();
    let text = (0..22)
        .map(|y| {
            (0..100)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("hello from mock"));
    assert!(text.contains("model: cli-mock"));
    println!("TUI real serve snapshot:\n{text}");
    web.send(&id, "APPROVE_TEST").await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while tui.state.current().unwrap().approvals.is_empty() {
            tui.receive().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(tui
        .state
        .current()
        .unwrap()
        .rows
        .iter()
        .any(|r| r.kind == "tool"));
    tui.approve("once").await.unwrap();
    let resolved = web.until("event", Some("permission.resolved")).await;
    assert_eq!(resolved["params"]["data"]["decision"], "once");
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tui.receive().await.unwrap();
            if tui.state.current().unwrap().approvals.is_empty()
                && tui.state.current().unwrap().run.is_none()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(f.dir.path().join("approved.txt").is_file());
    web.send(&id, "APPROVE_TEST AGAIN").await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while tui.state.current().unwrap().approvals.is_empty() {
            tui.receive().await.unwrap();
        }
    })
    .await
    .unwrap();
    let approval = tui
        .state
        .current()
        .unwrap()
        .approvals
        .values()
        .next()
        .unwrap()
        .clone();
    web.call(
        "permission.reply",
        json!({"permission_id":approval["permission_id"],"decision":"reject"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tui.receive().await.unwrap();
            if tui.state.current().unwrap().approvals.is_empty()
                && tui.state.current().unwrap().run.is_none()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    // Key handling uses the same Ctrl+C path in raw-mode Windows Terminal.
    web.send(&id, "SLOW_TEST").await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tui.receive().await.unwrap();
            if tui.state.current().unwrap().run.is_some() {
                break;
            }
        }
    })
    .await
    .unwrap();
    tui.send("OUTPUT_TEST queued by TUI").await.unwrap();
    assert!(!tui
        .handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL
        ))
        .await
        .unwrap());
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tui.receive().await.unwrap();
            let session = tui.state.current().unwrap();
            let queued_reply = session
                .rows
                .iter()
                .rposition(|row| row.kind == "user" && row.text == "OUTPUT_TEST queued by TUI")
                .is_some_and(|index| {
                    session.rows.iter().skip(index + 1).any(|row| {
                        row.kind == "assistant" && row.finalized && row.text == "hello from mock"
                    })
                });
            if session.run.is_none() && queued_reply {
                break;
            }
        }
    })
    .await
    .unwrap();
    // Completion of the queued run may take longer than the two-second exit
    // confirmation window. Reset it with navigation and assert a fresh pair.
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let selected = tui.state.selected.clone();
    assert!(!tui.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)).await.unwrap());
    assert_eq!(tui.state.selected, selected);
    let interrupt = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!tui.handle_key(interrupt).await.unwrap());
    assert!(tui.handle_key(interrupt).await.unwrap());
    let other = web
        .call(
            "session.create",
            json!({"workspace_path":f.dir.path(),"title":"web created"}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tui.receive().await.unwrap();
            tui.tick().await.unwrap();
            if tui
                .state
                .order
                .iter()
                .any(|id| id == other["session_id"].as_str().unwrap())
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    println!("TUI/web real serve: send, reply, model/effort/tier RPCs, tool approval and directory synchronization OK");
}

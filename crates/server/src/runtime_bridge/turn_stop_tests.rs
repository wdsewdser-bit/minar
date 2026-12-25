//! Stopping a turn that streams or runs a command.

use super::test_support::{command, Fixture};
use super::*;

#[cfg(windows)]
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_cancel_kills_bash_process_tree_and_prevents_later_write() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({"session_id":sid,
        "expected_seq":f.seq(&sid), "patch":{"policy_id":"auto_approve"}}),
            ),
        )
        .await
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("long-bash"), name: "bash".into(),
        input: json!({"shell":"power_shell", "cmd":"$PID | Out-File -Encoding ascii parent.pid; & powershell -NoProfile -NonInteractive -Command '$PID | Out-File -Encoding ascii child.pid; Start-Sleep -Seconds 4; Set-Content late.txt BAD'",
            "timeout_ms":60000, "rationale":"Test cancellation of the complete owning turn process tree"}),
    }]);
    let handle = f.service.ensure_session(&sid).unwrap();
    let turn_handle = handle.clone();
    let task = tokio::spawn(async move { turn_handle.submit_turn(TurnRequest::new("long bash")).await.unwrap() });
    let pid = |file| std::fs::read_to_string(root.join(file)).ok().and_then(|pid| pid.trim().parse::<u32>().ok());
    let (parent, child) = f.until("both processes", || pid("parent.pid").zip(pid("child.pid"))).await;
    assert!(harness_tools::is_process_alive(parent));
    assert!(harness_tools::is_process_alive(child));
    assert!(handle.cancel_run(RunId::new(format!("{sid}-run-1"))).await.unwrap());
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(!harness_tools::is_process_alive(parent));
    assert!(!harness_tools::is_process_alive(child));
    tokio::time::sleep(Duration::from_millis(4200)).await;
    assert!(!root.join("late.txt").exists());
}

/// The first stop cancels the turn it names and keeps what the model has said and measured so far.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_stop_cancels_a_streaming_turn_and_keeps_its_partial_text() {
    let raw = r#"partial output <note kind="progress" status="active">keep this note</note>"#;
    for partial in [Some(raw), None] {
        let f = Fixture::new();
        let sid = f.create();
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let first = match partial {
            Some(text) => ModelEvent::TextDelta { text: text.into() },
            None => ModelEvent::ContextSnapshot { input_tokens: 42 },
        };
        f.model.scripts.lock().unwrap().push_back(vec![first]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    "stop-send",
                    json!({
                        "session_id": sid, "skip_prefetch": true,
                        "content": [{"type": "text", "text": "long turn"}],
                    }),
                ),
            )
            .await
            .unwrap();
        // An event reaches the page and the store before it reaches the turn. A stop in between loses it.
        f.until("the turn to take the first event", || f.model.paused_streams.load(Ordering::SeqCst) == 1).await;
        match partial {
            Some(_) => assert!(!f.service.dispatcher.live_message_ids(&sid).is_empty()),
            None => assert!(f.events(&sid, "context.usage").iter().any(|e| e["context_tokens"] == 42)),
        }
        let run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
        let response = f
            .service
            .turn_interrupt(
                &f.admin,
                command(
                    "first-stop",
                    json!({
                        "session_id": sid, "run_id": run, "reason": "user_stop",
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(response["status"], "requested");
        let finalized = f.finalized(&sid).await;
        let msg_id = format!("msg_{run}");
        let expected =
            if partial.is_some() { "partial output" } else { "(The last turn was cancelled and is not finished.)" };
        assert_eq!(finalized["message_id"], msg_id);
        assert_eq!(finalized["text"].as_str().unwrap().trim(), expected);
        assert_eq!(finalized["complete"], false);
        assert_eq!(f.events(&sid, "message.finalized").iter().filter(|e| e["role"] == "assistant").count(), 1);
        assert_eq!(f.events(&sid, "message.part").len(), usize::from(partial.is_some()));
        let notes = f.events(&sid, "note.recorded");
        assert_eq!(notes.len(), usize::from(partial.is_some()));
        if partial.is_some() {
            assert_eq!(notes[0]["content"], "keep this note");
            assert_eq!(finalized["extracted_notes"][0], notes[0]["note_id"]);
        }
        let finished = f.events(&sid, "run.finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["status"], "cancelled");
        assert!(f.service.dispatcher.live_message_ids(&sid).is_empty());
        let online = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
        let restarted = f.restart().ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
        assert_eq!(online.window_messages, restarted.window_messages);
        assert_eq!(online.last_canonical_input_usage, restarted.last_canonical_input_usage);
        if partial.is_none() {
            assert_eq!(online.effective_window_tokens, 42);
        }
        assert_eq!(online.window_messages.iter().map(|m| m.role).collect::<Vec<_>>(), [Role::User, Role::Assistant]);
        assert_eq!(online.window_messages[1].id.as_str(), msg_id);
        assert_eq!(online.window_messages[1].blocks, vec![Block::Text { text: partial.unwrap_or(expected).into() }]);
    }
}

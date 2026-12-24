//! Turns that are cut off, and what the next request keeps of them.

use std::fs;
use std::sync::Arc;

use harness_runtime::actor::BoxFuture;
use harness_runtime::{
    reconstruct_session_context_from_events, SessionActorConfig, SessionActorHandle, ToolExecResult, ToolRunner,
    TurnRequest,
};
use harness_types::events::RunStatus;
use harness_types::features::ContextLimits;
use harness_types::message::Block;
use harness_types::{CallId, HarnessFeatures, ModelEvent, ProviderError, RequestCapabilities, SessionId, WorkspaceId};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};
use crate::support::{open_store_with_session, stored_config};

fn interrupted_attempt(text: &str, error: ProviderError) -> crate::fake::FakeStepScript {
    crate::fake::FakeStepScript::from_events(vec![
        Ok(ModelEvent::TextDelta { text: text.into() }),
        Ok(ModelEvent::ToolCall { call_id: CallId::new("unfinished"), name: "write".into(), input: json!({}) }),
        Err(error),
    ])
}

fn stream_reset() -> ProviderError {
    ProviderError::Transport { message: "error decoding response body".into(), retryable: true }
}

#[tokio::test(start_paused = true)]
async fn interrupted_api_turn_keeps_completed_tools_and_last_text_in_next_request() {
    use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
    for status in [RunStatus::Failed, RunStatus::Cancelled] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let sid = SessionId::new("interrupted");
        let wid = WorkspaceId::new("interrupted-ws");
        let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)));
        let mut step = FakeStepScript::tool_calls(vec![(CallId::new("done"), "read".into(), json!({"path":"a"}))]);
        step.events.insert(0, Ok(ModelEvent::TextDelta { text: "before tool".into() }));
        backend.push_script(step);
        if status == RunStatus::Failed {
            backend.push_scripts([
                interrupted_attempt("discard one", stream_reset()),
                interrupted_attempt("discard two", stream_reset()),
                interrupted_attempt("visible tail", stream_reset()),
            ]);
        } else {
            backend.push_script(interrupted_attempt("visible tail", ProviderError::Cancelled));
        }
        backend.push_script(FakeStepScript::text("resumed"));
        let tools = Arc::new(FakeToolRunner::new());
        tools.push_result(ToolExecResult::ok_readonly("stored result"));
        let spawn = |restored| {
            let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
                .with_store(store.clone())
                .with_workspace(wid.clone(), root.clone())
                .with_context_config(test_context_config(200_000, ContextLimits::default()));
            let cfg = if let Some(snapshot) = restored {
                cfg.with_reconstructed_context(snapshot).with_initial_run_seq(2)
            } else {
                cfg
            };
            SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap()
        };
        let actor = spawn(None);
        let first = actor.submit_turn(TurnRequest::new("original request")).await.unwrap();
        assert_eq!(first.status, status);
        assert_eq!(first.assistant_text, "before tool\nvisible tail");
        assert_eq!(tools.executed_calls().len(), 1);
        let live = actor.context_snapshot().await.unwrap();
        let restored = reconstruct_session_context_from_events(&store, &sid).unwrap();
        assert_eq!(live.window_messages, restored.window_messages);
        assert!(!live.window_messages.last().unwrap().complete);
        let actor = if status == RunStatus::Failed {
            actor.shutdown().await.unwrap();
            spawn(Some(restored))
        } else {
            actor
        };
        let second = actor.submit_turn(TurnRequest::new("1")).await.unwrap();
        assert_eq!(second.assistant_text, "resumed");
        let request = backend.recorded_requests().pop().unwrap();
        let blocks: Vec<_> = request.messages.iter().flat_map(|m| &m.blocks).collect();
        for expected in ["original request", "before tool", "visible tail"] {
            assert_eq!(
                blocks.iter().filter(|b| matches!(b, Block::Text { text } if text == expected)).count(),
                1,
                "{status:?}: {expected}: {blocks:?}"
            );
        }
        assert_eq!(
            blocks.iter().filter(|b| matches!(b, Block::ToolUse { call_id, .. } if call_id.as_str() == "done")).count(),
            1
        );
        assert_eq!(
            blocks
                .iter()
                .filter(|b| matches!(b, Block::ToolResult { call_id, content, is_error: false, .. }
            if call_id.as_str() == "done" && content == "stored result"))
                .count(),
            1
        );
        let sent = serde_json::to_string(&request.messages).unwrap();
        assert!(!sent.contains("unfinished") && !sent.contains("discard "));
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_api_step_retries_without_repeating_tools_or_replaying_bridge() {
    use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
    use harness_runtime::InputBoundary;
    for boundary in [InputBoundary::Api, InputBoundary::ClaudeSdk, InputBoundary::NextTurn] {
        let sid = SessionId::new("stream-retry");
        let backend =
            Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)).with_input_boundary(boundary));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId::new("done"), "read".into(), json!({}))]),
            interrupted_attempt("discard this", stream_reset()),
            FakeStepScript::text("fresh answer"),
        ]);
        let tools = Arc::new(FakeToolRunner::new());
        tools.push_result(ToolExecResult::ok_readonly("read once"));
        let cfg = stored_config(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid));
        let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap();
        let started = tokio::time::Instant::now();
        let result = actor.submit_turn(TurnRequest::new("test")).await.unwrap();
        let requests = backend.recorded_requests();
        assert_eq!(tools.executed_calls().len(), 1);
        if boundary == InputBoundary::Api {
            assert_eq!(result.status, RunStatus::Succeeded);
            assert_eq!(result.assistant_text, "fresh answer");
            assert_eq!(result.steps_executed, 2);
            assert!(started.elapsed() >= std::time::Duration::from_millis(250));
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1].messages, requests[2].messages);
        } else {
            assert_eq!(result.status, RunStatus::Failed);
            assert_eq!(requests.len(), 2);
        }
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_turn_keeps_user_input_in_context_online_and_after_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-cancelled-input".to_string());
    let workspace_id = WorkspaceId("ws-cancelled-input".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    let backend = Arc::new(crate::fake::FakeBackend::new(RequestCapabilities::native_api(200_000)));
    backend.push_scripts([
        crate::fake::FakeStepScript::text_with_cache_read("seed reply", 10_000),
        crate::fake::FakeStepScript::error(ProviderError::Cancelled),
        crate::fake::FakeStepScript::text("done"),
    ]);
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    handle.submit_turn(TurnRequest::new("seed input")).await.unwrap();
    let seed = handle.context_snapshot().await.unwrap();
    assert!(seed.last_canonical_input_usage.is_some());

    let first = handle.submit_turn(TurnRequest::new("original task")).await.unwrap();
    assert_eq!(first.status, RunStatus::Cancelled);
    let roles = |messages: &[harness_types::Message]| messages.iter().map(|m| m.role).collect::<Vec<_>>();
    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(
        roles(&online.window_messages[seed.window_messages.len()..]),
        vec![harness_types::Role::User, harness_types::Role::Assistant]
    );
    assert_eq!(online.last_canonical_input_usage, seed.last_canonical_input_usage);
    let restored = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(restored.window_messages, online.window_messages);
    assert_eq!(restored.last_canonical_input_usage, online.last_canonical_input_usage);

    handle.submit_turn(TurnRequest::new("continue")).await.unwrap();
    let request = backend.recorded_requests().pop().unwrap();
    let sent = serde_json::to_string(&request.messages).unwrap();
    assert_eq!(sent.matches("original task").count(), 1);
    // An assistant message must separate the cancelled input from the new one.
    let old =
        request.messages.iter().position(|m| serde_json::to_string(m).unwrap().contains("original task")).unwrap();
    assert_eq!(request.messages[old + 1].role, harness_types::Role::Assistant);
    handle.shutdown().await.unwrap();
}

fn assert_tool_calls_paired(messages: &[harness_types::message::Message], label: &str) {
    let results: Vec<&CallId> = messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            Block::ToolResult { call_id, .. } => Some(call_id),
            _ => None,
        })
        .collect();
    for block in messages.iter().flat_map(|m| m.blocks.iter()) {
        if let Block::ToolUse { call_id, .. } = block {
            assert!(results.contains(&call_id), "{label}: tool_use {call_id:?} has no tool_result");
        }
    }
}

struct BlockingToolRunner {
    started: Arc<tokio::sync::Notify>,
}

impl ToolRunner for BlockingToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            cancel.cancelled().await;
            ToolExecResult::ok_readonly("partial output before stop")
        })
    }
}

async fn run_unfinished_notification_tool_turn(cancel_while_running: bool) {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-wake-tools".to_string());
    let workspace_id = WorkspaceId("ws-wake-tools".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    store
        .enqueue_job_notification(
            "notif-wake-tools",
            session_id.as_str(),
            "job.bridge",
            &json!({"job_id": "job-wake-tools", "status": "succeeded"}).to_string(),
            1_700_000_000_500,
        )
        .unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::ToolCall {
                    call_id: CallId("c-wake-1".to_string()),
                    name: "grep_search".to_string(),
                    input: json!({"pattern": "a"}),
                },
                ModelEvent::ToolCall {
                    call_id: CallId("c-wake-2".to_string()),
                    name: "grep_search".to_string(),
                    input: json!({"pattern": "b"}),
                },
                ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
            ],
        }],
    ));
    let started = Arc::new(tokio::sync::Notify::new());
    let tools = Arc::new(BlockingToolRunner { started: Arc::clone(&started) });
    let mut cfg =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id.clone(), ws_root.clone())
            .with_context_config(test_context_config(200_000, ContextLimits::default()));
    if !cancel_while_running {
        cfg.max_steps_per_turn = 1;
    }
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    let mut wake = TurnRequest::new("background job finished");
    wake.job_notification_ids = vec!["notif-wake-tools".to_string()];
    let reply = handle.submit_turn_channel(wake).await.unwrap();
    let expected = if cancel_while_running {
        tokio::time::timeout(std::time::Duration::from_secs(30), started.notified()).await.unwrap();
        assert!(handle.cancel_active_turn().await.unwrap());
        RunStatus::Cancelled
    } else {
        RunStatus::Failed
    };
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), reply).await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.status, expected);

    let window = handle.context_snapshot().await.unwrap().window_messages;
    assert!(window.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::ToolUse { .. }))));
    assert_tool_calls_paired(&window, "live window");
    if cancel_while_running {
        // A finished call keeps its output; a call that never started is marked as cancelled.
        let result_of = |id: &str| {
            window
                .iter()
                .flat_map(|m| m.blocks.iter())
                .find_map(|b| match b {
                    Block::ToolResult { call_id, content, .. } if call_id.0 == id => Some(content.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(result_of("c-wake-1"), "partial output before stop");
        assert!(result_of("c-wake-2").starts_with("CANCELLED:"));
    }
    let rebuilt = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_tool_calls_paired(&rebuilt.window_messages, "rebuilt window");

    handle.submit_turn(TurnRequest::new("next question")).await.unwrap();
    let last = backend.requests().pop().unwrap();
    assert_tool_calls_paired(&last.messages, "next request");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_notification_tool_batch_pairs_every_tool_call() {
    run_unfinished_notification_tool_turn(true).await;
}

#[tokio::test]
async fn notification_turn_over_step_limit_pairs_every_tool_call() {
    run_unfinished_notification_tool_turn(false).await;
}

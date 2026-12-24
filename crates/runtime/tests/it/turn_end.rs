//! The reason a turn ends with: empty and cut-off replies.

use std::sync::Arc;

use harness_runtime::{
    FakeBackend, FakeStepScript, FakeToolRunner, RuntimeError, SessionActorHandle, SessionActorState, TurnRequest,
    RUN_FINISHED_REASON_EMPTY_RESPONSE, RUN_FINISHED_REASON_SUCCEEDED,
};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::{
    CallId, HarnessFeatures, ModelSelector, OverrideDuration, RequestCapabilities, SessionId, ThinkingLevel, Tier,
};
use serde_json::json;

use crate::support::config::agy_claude_router;
use crate::support::scripted::spawn_actor;
use crate::support::stored_config;

#[tokio::test]
async fn empty_model_turn_and_empty_user_input_behave_cleanly() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_script(FakeStepScript::empty());

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    // 空输入边界拒绝，不影响状态机继续服务 / Empty user input rejected cleanly.
    let err = actor
        .submit_turn(TurnRequest::new(
            "   
	 ",
        ))
        .await
        .expect_err("empty input rejected");
    assert_eq!(err, RuntimeError::EmptyTurnInput);
    assert_eq!(actor.snapshot().await.expect("snap").state, SessionActorState::Idle);

    // 模型空回合（无文本、无工具调用），仍执行归还档位与只读保缓存。
    let sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };
    let empty_turn =
        actor.submit_turn(TurnRequest::new("say nothing").with_override(sel)).await.expect("empty model turn");
    assert_eq!(empty_turn.status, RunStatus::Succeeded);
    assert_eq!(empty_turn.assistant_text, "");
    assert_eq!(empty_turn.steps_executed, 1);
    assert!(empty_turn.reverted_to_baseline);
    assert_eq!(empty_turn.post_turn_target.model_id, "4h");
    assert!(!empty_turn.squash_triggered);
    assert!(empty_turn.hot_cache_preserved);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn empty_model_response_has_distinct_run_finished_reason_from_readonly_turn() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::empty(),
        FakeStepScript::tool_calls(vec![(CallId("r1".into()), "h.read".into(), json!({"path": "Cargo.toml"}))]),
        FakeStepScript::text("inspected Cargo.toml"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let empty_out = actor.submit_turn(TurnRequest::new("empty response turn")).await.expect("empty response turn");
    let readonly_out = actor.submit_turn(TurnRequest::new("normal readonly turn")).await.expect("normal readonly turn");

    let extract_reason = |events: &[PersistentEvent]| -> String {
        events
            .iter()
            .find_map(|e| match e {
                PersistentEvent::RunFinished { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .expect("RunFinished event")
    };

    let empty_reason = extract_reason(&empty_out.events);
    let readonly_reason = extract_reason(&readonly_out.events);

    assert_eq!(empty_reason, RUN_FINISHED_REASON_EMPTY_RESPONSE);
    assert_eq!(readonly_reason, RUN_FINISHED_REASON_SUCCEEDED);
    assert_ne!(empty_reason, readonly_reason);
    assert!(!empty_out.squash_triggered);
    assert!(empty_out.hot_cache_preserved);
    assert!(!readonly_out.squash_triggered);
    assert!(readonly_out.hot_cache_preserved);

    actor.shutdown().await.expect("shutdown");
}

fn truncated_script(text: &str, finish_reason: &str) -> FakeStepScript {
    FakeStepScript {
        events: vec![
            Ok(harness_types::ModelEvent::TextDelta { text: text.to_string() }),
            Ok(harness_types::ModelEvent::Finished {
                finish_reason: finish_reason.to_string(),
                native_finish_reason: None,
            }),
        ],
        delay: None,
        on_start: None,
        wait_for_release: None,
    }
}

#[tokio::test]
async fn truncated_reply_finishes_with_explicit_truncation_reason() {
    for finish in ["length", "max_tokens"] {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        backend.push_script(truncated_script("a half written answ", finish));
        let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), backend, Arc::new(FakeToolRunner::new()));
        let outcome = handle.submit_turn(TurnRequest::new("write a lot")).await.expect("turn");
        assert_eq!(outcome.status, RunStatus::Succeeded);
        let finished = outcome
            .events
            .iter()
            .find_map(|e| match e {
                PersistentEvent::RunFinished { reason, truncation, .. } => Some((reason.clone(), truncation.clone())),
                _ => None,
            })
            .expect("run.finished");
        assert_eq!(finished.0, harness_runtime::RUN_FINISHED_REASON_TRUNCATED);
        assert_eq!(finished.1.as_deref(), Some(finish));
    }
    // A normal stop carries no truncation.
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_script(FakeStepScript::text("done"));
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), backend, Arc::new(FakeToolRunner::new()));
    let outcome = handle.submit_turn(TurnRequest::new("short")).await.expect("turn");
    assert!(outcome.events.iter().any(|e| matches!(e, PersistentEvent::RunFinished { truncation: None, reason, .. } if reason == RUN_FINISHED_REASON_SUCCEEDED)));
}

#[tokio::test]
async fn auto_continue_resumes_a_truncated_reply_only_when_enabled() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([truncated_script("first half, ", "length"), FakeStepScript::text("second half")]);
    let mut cfg =
        stored_config(SessionId("sess-test".to_string()), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    cfg.auto_continue_on_truncation = true;
    let handle = SessionActorHandle::spawn(cfg, Arc::clone(&backend), Arc::new(FakeToolRunner::new())).expect("spawn");
    let outcome = handle.submit_turn(TurnRequest::new("long answer")).await.expect("turn");
    assert!(
        outcome.assistant_text.contains("first half") && outcome.assistant_text.contains("second half"),
        "{}",
        outcome.assistant_text
    );
    assert!(outcome.events.iter().any(|e| matches!(e, PersistentEvent::RunFinished { truncation: None, .. })));
    assert_eq!(backend.recorded_requests().len(), 2);
}

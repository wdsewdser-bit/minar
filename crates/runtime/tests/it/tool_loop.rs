//! A model that repeats failing calls.

use std::sync::Arc;

use harness_runtime::{SessionActorHandle, ToolExecResult, TurnRequest};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::{CallId, HarnessFeatures, SessionId, Tier};
use serde_json::json;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::agy_claude_router;
use crate::support::scripted::{spawn_actor, ConsultBackend};
use crate::support::stored_config;

fn tool_loop_failure(output: &str) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(output) }
}

fn tool_loop_call(id: usize, input: usize) -> (CallId, String, serde_json::Value) {
    (CallId(format!("loop-{id}")), "run_code".to_owned(), json!({"input": input}))
}

fn loop_actor(backend: Arc<ConsultBackend>, tools: Arc<FakeToolRunner>) -> SessionActorHandle {
    let mut cfg =
        stored_config(SessionId("loop-test".into()), HarnessFeatures::vanilla_classic(), agy_claude_router(Tier::Med));
    cfg.auto_retry_safety_block = true;
    SessionActorHandle::spawn(cfg, backend, tools).expect("spawn session actor")
}

fn push_failing_steps(backend: &ConsultBackend, tools: &FakeToolRunner, from: usize, to: usize) {
    backend.0.push_scripts((from..=to).map(|n| FakeStepScript::tool_calls(vec![tool_loop_call(n, 0)])));
    tools.push_results((from..=to).map(|n| tool_loop_failure(&format!("bad input {n}"))));
}

#[tokio::test]
async fn tool_loop_diagnosis_error_counts_as_progressing_until_three_diagnoses_are_spent() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_scripts((1..=31).map(|n| FakeStepScript::tool_calls(vec![tool_loop_call(n, 0)])));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![tool_loop_call(32, 0), tool_loop_call(33, 1)]),
        FakeStepScript::text("model must not be called again"),
    ]);
    tools.push_results((1..=32).map(|n| tool_loop_failure(&format!("bad input {n}"))));
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("try the tool")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.events.iter().any(|event| matches!(event, PersistentEvent::RunFinished { reason, .. }
        if reason == "tool loop: same call failed 8 times after 3 diagnoses: bad input 32")));
    assert_eq!(backend.recorded_requests().len(), 32);
    assert_eq!(tools.executed_calls().len(), 32);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_loop_progressing_verdict_injects_the_hint_and_continues() {
    let backend = Arc::new(ConsultBackend(FakeBackend::default()));
    let tools = Arc::new(FakeToolRunner::new());
    push_failing_steps(&backend, &tools, 1, 7);
    backend.0.push_scripts([
        FakeStepScript::tool_calls(vec![tool_loop_call(8, 0), tool_loop_call(9, 1)]),
        FakeStepScript::text("VERDICT: progressing\nHINT: use the absolute path instead"),
        FakeStepScript::text("recovered"),
    ]);
    tools.push_results([tool_loop_failure("bad input 8")]);
    let actor = loop_actor(backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("try the tool")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.assistant_text, "recovered");
    let requests = backend.0.recorded_requests();
    assert_eq!(requests.len(), 10);
    assert!(requests[8].step_id.0.starts_with("shadow-consult:"));
    assert_eq!(requests[8].tools_schema["tools"], json!([]));
    assert!(
        matches!(&requests[9].messages.last().unwrap().blocks[0], harness_types::Block::HarnessNote { source, text }
        if source == "tool_loop_diagnosis" && text.contains("use the absolute path instead"))
    );
    // The nudge rides along with the third identical failure.
    assert!(serde_json::to_string(&requests[3].messages).unwrap().contains("keeps failing with the same result"));
    assert!(!serde_json::to_string(&requests[2].messages).unwrap().contains("keeps failing with the same result"));
    assert_eq!(tools.executed_calls().len(), 8);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_loop_loop_verdict_fails_the_run_with_the_diagnosis_reason() {
    let backend = Arc::new(ConsultBackend(FakeBackend::default()));
    let tools = Arc::new(FakeToolRunner::new());
    push_failing_steps(&backend, &tools, 1, 7);
    backend.0.push_scripts([
        FakeStepScript::tool_calls(vec![tool_loop_call(8, 0), tool_loop_call(9, 1)]),
        FakeStepScript::text("VERDICT: loop\nHINT: the same missing file is requested every time"),
        FakeStepScript::text("model must not be called again"),
    ]);
    tools.push_results([tool_loop_failure("bad input 8")]);
    let actor = loop_actor(backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("try the tool")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.events.iter().any(|event| matches!(event, PersistentEvent::RunFinished { reason, .. }
        if reason.contains("diagnosis judged it a loop") && reason.contains("same missing file"))));
    assert_eq!(backend.0.recorded_requests().len(), 9);
    assert_eq!(tools.executed_calls().len(), 8);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_loop_ceiling_fails_after_three_progressing_diagnoses() {
    let backend = Arc::new(ConsultBackend(FakeBackend::default()));
    let tools = Arc::new(FakeToolRunner::new());
    push_failing_steps(&backend, &tools, 1, 8);
    backend.0.push_script(FakeStepScript::text("VERDICT: progressing\nHINT: try another argument"));
    push_failing_steps(&backend, &tools, 9, 16);
    backend.0.push_script(FakeStepScript::text("VERDICT: progressing\nHINT: try yet another argument"));
    push_failing_steps(&backend, &tools, 17, 24);
    backend.0.push_script(FakeStepScript::text("VERDICT: progressing\nHINT: one more argument"));
    push_failing_steps(&backend, &tools, 25, 32);
    backend.0.push_script(FakeStepScript::text("model must not be called again"));
    let actor = loop_actor(backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("try the tool")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.events.iter().any(|event| matches!(event, PersistentEvent::RunFinished { reason, .. }
        if reason == "tool loop: same call failed 8 times after 3 diagnoses: bad input 32")));
    assert_eq!(backend.0.recorded_requests().len(), 35);
    assert_eq!(tools.executed_calls().len(), 32);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn reported_blocker_stops_the_batch_and_allows_a_follow_up() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    let summary = "Missing a build credential; checked the environment and local config.";
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (CallId::new("blocker"), "report_blocker".into(), json!({"summary": summary})),
            tool_loop_call(1, 0),
        ]),
        FakeStepScript::text("continued"),
    ]);
    tools.push_results([ToolExecResult::ok_readonly("ok").with_harness_note("report_blocker", summary)]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("build")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    let expected = format!("needs_human: {summary}");
    assert!(outcome
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == &expected)));
    assert_eq!(outcome.tool_outputs.len(), 1);
    assert_eq!(outcome.tool_outputs[0].output, "ok");
    assert!(!outcome.tool_outputs[0].is_error);
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(backend.recorded_requests().len(), 1);

    let next = actor.submit_turn(TurnRequest::new("here is the credential")).await.unwrap();
    assert_eq!(next.status, RunStatus::Succeeded);
    assert_eq!(next.assistant_text, "continued");
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn cut_off_tool_arguments_go_back_to_the_model() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    let cut = harness_types::decode_tool_arguments(r#"{"code":"unfinished"#);
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("cut"), "run_code".into(), cut), tool_loop_call(1, 0)]),
        FakeStepScript::text("recovered"),
    ]);
    tools.push_results([ToolExecResult::ok_readonly("ok")]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("write the file")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.assistant_text, "recovered");
    assert!(outcome.tool_outputs[0].is_error && outcome.tool_outputs[0].output.contains("nothing ran"));
    assert_eq!(outcome.tool_outputs[1].output, "ok");
    assert_eq!(tools.executed_calls().len(), 1, "the cut-off call must not reach the tool");
    assert_eq!(backend.recorded_requests().len(), 2);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_loop_success_resets_the_streak() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_scripts((1..=15).map(|n| FakeStepScript::tool_calls(vec![tool_loop_call(n, 0)])));
    backend.push_scripts([FakeStepScript::text("done")]);
    tools.push_results((1..=15).map(|n| {
        if n == 8 {
            ToolExecResult::ok_readonly("same output text")
        } else {
            tool_loop_failure("same output text")
        }
    }));
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend, tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("try the tool again")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(tools.executed_calls().len(), 15);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_loop_repeated_error_stops_even_when_inputs_change() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_scripts((1..=33).map(|n| FakeStepScript::tool_calls(vec![tool_loop_call(n, n)])));
    tools.push_results((1..=32).map(|_| tool_loop_failure("service unavailable")));
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools);
    let outcome = actor.submit_turn(TurnRequest::new("vary the input")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.events.iter().any(|event| matches!(event, PersistentEvent::RunFinished { reason, .. }
        if reason == "tool loop: same error repeated 8 times after 3 diagnoses: service unavailable")));
    assert_eq!(backend.recorded_requests().len(), 32);
    actor.shutdown().await.unwrap();
}

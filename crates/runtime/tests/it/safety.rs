//! Refusals by the safety filter of a provider.

use std::fs;
use std::sync::Arc;

use harness_runtime::{SessionActorConfig, SessionActorHandle, ToolExecResult, TurnRequest};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::{
    CallId, ChannelKind, HarnessFeatures, ModelEvent, ProviderError, RequestCapabilities, SessionId, Tier, WorkspaceId,
};
use serde_json::json;
use tempfile::TempDir;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, one_provider_router, test_context_config};
use crate::support::scripted::spawn_actor;
use crate::support::{open_store_with_session, stored_config};

fn safeguards_error() -> FakeStepScript {
    FakeStepScript::error(ProviderError::Transport {
        message: "API Error: Opus 5.5's safeguards flagged this message (https://www.anthropic.com/legal/aup). Details: `[cyber]`".into(),
        retryable: false,
    })
}

/// Plays the Claude bridge: when the retried step starts, preview and commit the window switch.
async fn simulate_bridge_switch(handle: &SessionActorHandle, run: &str, old: &str, new: &str) {
    use harness_runtime::rewind::NativeHandoffCommit;
    let preview = handle.bridge_handoff(run.into(), None, None).await.unwrap();
    let epoch = preview["epoch_id"].as_str().unwrap().to_owned();
    handle
        .bridge_handoff(
            run.into(),
            Some(epoch),
            Some(NativeHandoffCommit {
                backend_kind: "claude-bridge".into(),
                run_id: run.into(),
                old_ref: old.into(),
                new_ref: new.into(),
                token: format!("tok-{new}"),
                input_tokens: 10_000,
                forced: true,
                system_prompt: None,
                first_sdk_request: None,
            }),
        )
        .await
        .unwrap();
}

const SAFEGUARDS: &str = "API Error: the safeguards flagged this message. Details: [cyber]";

/// The clients that keep their conversation by themselves, and with it a refused step, and whether the session lets its
/// window change inside a turn. The bridge of the Claude SDK opens the new window itself while it does.
const CLIENTS: [(ChannelKind, bool); 5] = [
    (ChannelKind::ClaudeSdk, false),
    (ChannelKind::ClaudeInteractive, false),
    (ChannelKind::ClaudeInteractive, true),
    (ChannelKind::AgyCli, false),
    (ChannelKind::AgyCli, true),
];

/// A session on the Claude SDK that can move to a new window inside a turn.
async fn safety_handoff_fixture(
    sid: &str,
    scripts: Vec<FakeStepScript>,
) -> (TempDir, Arc<FakeBackend>, Arc<FakeToolRunner>, SessionActorHandle) {
    fixture_on(ChannelKind::ClaudeSdk, sid, scripts)
}

fn fixture_on(
    channel: ChannelKind,
    sid: &str,
    scripts: Vec<FakeStepScript>,
) -> (TempDir, Arc<FakeBackend>, Arc<FakeToolRunner>, SessionActorHandle) {
    fixture_with(HarnessFeatures::default(), channel, sid, scripts)
}

fn fixture_with(
    features: HarnessFeatures,
    channel: ChannelKind,
    sid: &str,
    scripts: Vec<FakeStepScript>,
) -> (TempDir, Arc<FakeBackend>, Arc<FakeToolRunner>, SessionActorHandle) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new(sid);
    let wid = WorkspaceId::new("ws-safety");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(FakeBackend::new(caps).with_channel(channel));
    backend.push_scripts(scripts);
    let mut cfg = SessionActorConfig::new(sid.clone(), features, one_provider_router(&sid))
        .with_store(store)
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    cfg.auto_retry_safety_block = true;
    let tools = Arc::new(FakeToolRunner::new());
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap();
    (tmp, backend, tools, handle)
}

fn warning_codes_of(events: &[PersistentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            PersistentEvent::ProviderWarning { code, .. } => Some(code.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn bridge_safety_block_switches_to_a_new_window_then_retry_succeeds() {
    use crate::fake::FakeStepScript;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_tmp, backend, tools, handle) = safety_handoff_fixture(
        "safety-switch",
        vec![
            FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), serde_json::json!({"path":"x"}))]),
            safeguards_error(),
            FakeStepScript::text("continued").with_barriers(started.clone(), release.clone()),
        ],
    )
    .await;
    tools.push_results([ToolExecResult::ok_readonly("first result")]);
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(backend.safety_window_arms(), 1, "the retry must be preceded by a window switch request");
    simulate_bridge_switch(&handle, "safety-switch-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(out.assistant_text, "continued");
    assert_eq!(warning_codes_of(&out.events), vec!["SAFETY_BLOCK_RETRY"]);
    assert!(out.events.iter().any(|e| matches!(e, PersistentEvent::ProviderWarning { message, .. }
        if message.contains("(category: cyber); it is tried again in a new window (attempt 1)"))));
    assert_eq!(backend.recorded_requests().len(), 3);
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(out.tool_outputs[0].output, "first result");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_step_after_a_handoff_does_not_report_the_old_window_size() {
    use crate::fake::FakeStepScript;
    use tokio::sync::Notify;
    const OLD_WINDOW_TOKENS: u64 = 150_000;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut measured = FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), json!({"path":"x"}))]);
    measured.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens: OLD_WINDOW_TOKENS }));
    let mut failing =
        FakeStepScript::error(ProviderError::Transport { message: "connection reset".into(), retryable: false });
    // The bridge commits its new window while the second step is in flight.
    failing.on_start = Some(started.clone());
    failing.wait_for_release = Some(release.clone());
    let (_tmp, _backend, tools, handle) = safety_handoff_fixture("stale-size", vec![measured, failing]).await;
    tools.push_results([ToolExecResult::ok_readonly("first result")]);
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    simulate_bridge_switch(&handle, "stale-size-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Failed);
    let after = handle.context_snapshot().await.unwrap();
    assert!(
        after.effective_window_tokens < OLD_WINDOW_TOKENS,
        "the new window was reported with the old window's {} tokens",
        after.effective_window_tokens
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bridge_safety_block_in_the_new_window_stops_without_switching_again() {
    assert_safety_retry_stops_in_new_window(safeguards_error()).await;
    let mut refusal = FakeStepScript::text("");
    refusal.events = vec![Ok(ModelEvent::Finished { finish_reason: "refusal".into(), native_finish_reason: None })];
    assert_safety_retry_stops_in_new_window(refusal).await;
}

async fn assert_safety_retry_stops_in_new_window(mut blocked: FakeStepScript) {
    use crate::fake::FakeStepScript;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    // Wait for the simulated bridge to commit before delivering the second block.
    blocked.on_start = Some(started.clone());
    blocked.wait_for_release = Some(release.clone());
    let (_tmp, backend, _tools, handle) =
        safety_handoff_fixture("safety-twice", vec![safeguards_error(), blocked, FakeStepScript::text("must not run")])
            .await;
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    simulate_bridge_switch(&handle, "safety-twice-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Failed);
    assert_eq!(backend.safety_window_arms(), 1, "only one window switch per user message");
    assert_eq!(backend.recorded_requests().len(), 2);
    assert_eq!(warning_codes_of(&out.events), vec!["SAFETY_BLOCK_RETRY", "SAFETY_BLOCK_RETRY_EXHAUSTED"]);
    assert!(out.events.iter().any(|e| matches!(e, PersistentEvent::ProviderWarning { message, .. }
        if message.starts_with("Still blocked in the new window") && message.contains("; stopped."))));
    handle.shutdown().await.unwrap();
}

fn refusal_script(text: &str, native: &str, call: Option<&str>) -> FakeStepScript {
    let mut events = vec![Ok(ModelEvent::TextDelta { text: text.to_string() })];
    if let Some(name) = call {
        events.push(Ok(ModelEvent::ToolCall {
            call_id: CallId::new("blocked-call"),
            name: name.into(),
            input: json!({"path": "x"}),
        }));
    }
    events.push(Ok(ModelEvent::Finished {
        finish_reason: native.to_string(),
        native_finish_reason: Some(native.to_string()),
    }));
    FakeStepScript::from_events(events)
}

fn warning_codes(events: &[PersistentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            PersistentEvent::ProviderWarning { code, .. } => Some(code.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn safety_block_without_retry_warns_and_fails() {
    let backend = Arc::new(FakeBackend::default());
    backend.push_script(refusal_script("", "refusal", None));
    let cfg = stored_config(SessionId("child".into()), HarnessFeatures::default(), agy_claude_router(Tier::Med));
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();
    let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
    assert_eq!(out.status, RunStatus::Failed);
    assert_eq!(warning_codes(&out.events), vec!["SAFETY_BLOCK_STOPPED"]);
}

#[tokio::test]
async fn safety_block_retries_without_running_blocked_tools_and_the_model_continues() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_scripts([refusal_script("partial ", "refusal", Some("read")), FakeStepScript::text("continued")]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("do it")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(outcome.assistant_text.contains("continued"), "{}", outcome.assistant_text);
    assert!(tools.executed_calls().is_empty(), "blocked tool call must not run");
    assert_eq!(backend.recorded_requests().len(), 2);
    assert_eq!(warning_codes(&outcome.events), vec!["SAFETY_BLOCK_RETRY"]);
    assert!(outcome
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::ProviderWarning { message, .. } if message.contains("(attempt 1)"))));
    let second = &backend.recorded_requests()[1];
    let blocks: Vec<&harness_types::Block> = second.messages.iter().flat_map(|m| m.blocks.iter()).collect();
    assert!(blocks.iter().any(|b| matches!(b, harness_types::Block::HarnessNote { source, text } if source == "safety_block" && text.contains("report_safety_block"))), "retry notice must reach the model");
    assert!(
        !blocks.iter().any(|b| matches!(b, harness_types::Block::ToolUse { .. })),
        "blocked tool call must not enter history"
    );
}

#[tokio::test]
async fn safety_block_then_report_safety_block_stops_retrying() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    let reason = "The request asks for credential theft.";
    backend.push_scripts([
        refusal_script("", "content_filter", None),
        FakeStepScript::tool_calls(vec![(CallId::new("sb"), "report_safety_block".into(), json!({"reason": reason}))]),
        FakeStepScript::text("must not run"),
    ]);
    tools.push_results([ToolExecResult::ok_readonly("ok").with_harness_note("report_safety_block", reason)]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("do it")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    let expected = format!("safety_block: {reason}");
    assert!(outcome
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == &expected)));
    assert_eq!(backend.recorded_requests().len(), 2);
    assert_eq!(warning_codes(&outcome.events), vec!["SAFETY_BLOCK_RETRY"]);
}

#[tokio::test]
async fn consecutive_safety_blocks_stop_after_the_retry_limit_and_reset_on_a_new_message() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    let limit = harness_runtime::MAX_SAFETY_RETRIES as usize;
    let mut scripts: Vec<FakeStepScript> = (0..=limit).map(|_| refusal_script("", "refusal", Some("read"))).collect();
    scripts.push(refusal_script("", "refusal", None)); // first block of the next user message
    scripts.push(FakeStepScript::text("fresh"));
    backend.push_scripts(scripts);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("do it")).await.unwrap();
    assert_eq!(backend.recorded_requests().len(), limit + 1);
    let codes = warning_codes(&outcome.events);
    assert_eq!(codes.iter().filter(|c| *c == "SAFETY_BLOCK_RETRY").count(), limit);
    assert_eq!(codes.last().map(String::as_str), Some("SAFETY_BLOCK_RETRY_EXHAUSTED"));
    assert!(outcome.events.iter().any(|e| matches!(e, PersistentEvent::ProviderWarning { message, .. } if message.contains(&format!("Blocked {} times in a row; it is not tried again", limit + 1)))));
    assert!(tools.executed_calls().is_empty());
    let next = actor.submit_turn(TurnRequest::new("again")).await.unwrap();
    assert_eq!(next.assistant_text, "fresh");
    assert_eq!(warning_codes(&next.events), vec!["SAFETY_BLOCK_RETRY"]);
}

fn bridge_safeguards_error() -> FakeStepScript {
    FakeStepScript::error(ProviderError::Transport {
        message: "API Error: Opus 5.5's safeguards flagged this message (https://www.anthropic.com/legal/aup).\n\nIt looked like a request for Claude's internal reasoning.".into(),
        retryable: false,
    })
}

#[tokio::test]
async fn safety_block_after_tool_is_not_replayed() {
    use harness_types::Block;
    let backend = Arc::new(FakeBackend::default());
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), json!({"path":"x"}))]),
        refusal_script("blocked partial", "refusal", Some("read")),
        FakeStepScript::text("continued"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_results([ToolExecResult::ok_readonly("first result")]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::default(), backend.clone(), tools.clone());
    let out = actor.submit_turn(TurnRequest::new("work")).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(out.assistant_text, "continued");
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(backend.safety_window_arms(), 0);
    assert_eq!(warning_codes(&out.events), vec!["SAFETY_BLOCK_RETRY"]);
    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 3);
    let blocks = requests[2].messages.iter().flat_map(|m| &m.blocks);
    let calls: Vec<_> = blocks
        .clone()
        .filter_map(|b| match b {
            Block::ToolUse { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["first"]);
    assert!(blocks.clone().any(|b| matches!(b, Block::ToolResult { call_id, content, .. }
        if call_id.as_str() == "first" && content == "first result")));
}

#[tokio::test]
async fn a_refusal_on_a_client_ends_the_turn_where_the_session_never_changes_its_window() {
    // Another try in the same native window cannot help.
    for channel in [ChannelKind::ClaudeSdk, ChannelKind::ClaudeInteractive, ChannelKind::AgyCli] {
        let backend = Arc::new(FakeBackend::default().with_channel(channel));
        backend.push_scripts([bridge_safeguards_error(), FakeStepScript::text("must not run")]);
        let tools = Arc::new(FakeToolRunner::new());
        let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools);
        let outcome = actor.submit_turn(TurnRequest::new("do it")).await.unwrap();
        assert_eq!(outcome.status, RunStatus::Failed, "{channel:?}");
        assert_eq!(backend.recorded_requests().len(), 1, "{channel:?}");
        assert_eq!(backend.safety_window_arms(), 0, "{channel:?}");
        assert_eq!(warning_codes(&outcome.events), ["SAFETY_BLOCK_RETRY_EXHAUSTED"], "{channel:?}");
        assert!(outcome.events.iter().any(
            |e| matches!(e, PersistentEvent::ProviderWarning { message, .. } if message.contains("no new window can be opened"))
        ));
    }
}

#[tokio::test]
async fn a_refusal_on_a_client_that_keeps_its_conversation_goes_on_in_a_new_window() {
    for (channel, enable_claude_in_turn_handoff) in CLIENTS {
        for blocked in
            [blocked_after("PARTIAL-BLOCKED-TEXT", SAFEGUARDS), refusal_script("PARTIAL-BLOCKED-TEXT", "refusal", None)]
        {
            let case = format!("{channel:?}, in a turn: {enable_claude_in_turn_handoff}");
            let features = HarnessFeatures { enable_claude_in_turn_handoff, ..HarnessFeatures::default() };
            let scripts = vec![blocked, FakeStepScript::text("continued")];
            let (_tmp, backend, _tools, handle) = fixture_with(features, channel, "safety-client", scripts);
            let out = handle.submit_turn(TurnRequest::new("do it")).await.unwrap();
            assert_eq!((out.status, out.assistant_text.as_str()), (RunStatus::Succeeded, "continued"), "{case}");
            assert_eq!(warning_codes(&out.events), ["SAFETY_BLOCK_RETRY"], "{case}");
            let windows = out.events.iter().filter(|e| matches!(e, PersistentEvent::ContextActivated { .. }));
            assert_eq!(windows.count(), 1, "{case}");
            assert_eq!(backend.safety_window_arms(), 0, "{case}: no bridge can open the window");
            let requests = backend.recorded_requests();
            assert_eq!(requests.len(), 2, "{case}");
            let sent = format!("{:?} {:?}", requests[1].system_layers, requests[1].messages);
            assert!(sent.contains("do it") && sent.contains("you are now in a new window"), "{case}: {sent}");
            assert!(!sent.contains("PARTIAL-BLOCKED-TEXT"), "{case}: {sent}");
            handle.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_second_refusal_in_the_new_window_of_a_client_ends_the_turn() {
    for (channel, enable_claude_in_turn_handoff) in CLIENTS {
        let features = HarnessFeatures { enable_claude_in_turn_handoff, ..HarnessFeatures::default() };
        let scripts = vec![safeguards_error(), safeguards_error(), FakeStepScript::text("must not run")];
        let (_tmp, backend, _tools, handle) = fixture_with(features, channel, "safety-client-twice", scripts);
        let out = handle.submit_turn(TurnRequest::new("do it")).await.unwrap();
        assert_eq!((out.status, backend.recorded_requests().len()), (RunStatus::Failed, 2), "{channel:?}");
        let codes = warning_codes(&out.events);
        assert_eq!(codes, ["SAFETY_BLOCK_RETRY", "SAFETY_BLOCK_RETRY_EXHAUSTED"], "{channel:?}");
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn api_refusal_retry_drops_the_blocked_step_from_the_next_request() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_scripts([
        refusal_script("PARTIAL-BLOCKED-TEXT ", "refusal", Some("read")),
        FakeStepScript::text("continued"),
    ]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend.clone(), tools.clone());
    let outcome = actor.submit_turn(TurnRequest::new("do it")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(!outcome.assistant_text.contains("PARTIAL-BLOCKED-TEXT"), "{}", outcome.assistant_text);
    assert_eq!(backend.safety_window_arms(), 0, "API channel has no native window to switch");
    let second = &backend.recorded_requests()[1];
    let texts: Vec<String> = second.messages.iter().flat_map(|m| m.blocks.iter()).map(|b| format!("{b:?}")).collect();
    assert!(
        !texts.iter().any(|t| t.contains("PARTIAL-BLOCKED-TEXT")),
        "blocked reply leaked into the retry: {texts:?}"
    );
    assert!(
        !second.messages.iter().any(|m| m.role == harness_types::Role::Assistant),
        "blocked step must not be resent"
    );
    let notes: Vec<String> = second
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            harness_types::Block::HarnessNote { source, text } if source == "safety_block" => Some(text.to_lowercase()),
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 1);
    for word in ["thinking", "reasoning", "思考", "推理", "转写", "会话记录", "transcript"] {
        assert!(!notes[0].contains(word), "notice must not contain {word}");
    }
}

/// The filter refuses a step after the model has said something, and the request fails.
fn blocked_after(text: &str, message: &str) -> FakeStepScript {
    FakeStepScript::from_events(vec![
        Ok(ModelEvent::TextDelta { text: text.into() }),
        Err(ProviderError::Transport { message: message.into(), retryable: false }),
    ])
}

#[tokio::test]
async fn a_block_that_comes_as_an_error_only_drops_the_step_where_the_actor_owns_the_window() {
    const FILTERED: &str =
        "HTTP 400: The response was filtered due to the prompt triggering Azure OpenAI's content management policy.";
    const FLAGGED: &str =
        "HTTP 400: Your request was flagged as potentially violating our usage policy (code: invalid_prompt)";
    for (channel, message) in [
        (ChannelKind::Anthropic, SAFEGUARDS),
        (ChannelKind::Responses, FLAGGED),
        (ChannelKind::Chat, FILTERED),
        (ChannelKind::ChatGpt, FLAGGED),
        (ChannelKind::AgyGateway, SAFEGUARDS),
    ] {
        let (_tmp, backend, tools, handle) = fixture_on(
            channel,
            "safety-api",
            vec![
                FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), json!({"path":"x"}))]),
                blocked_after("PARTIAL-BLOCKED-TEXT", message),
                FakeStepScript::text("continued"),
            ],
        );
        tools.push_results([ToolExecResult::ok_readonly("first result")]);
        let out = handle.submit_turn(TurnRequest::new("do it")).await.unwrap();
        assert_eq!(out.status, RunStatus::Succeeded, "{channel:?}");
        assert_eq!(out.assistant_text, "continued", "{channel:?}");
        assert_eq!(warning_codes(&out.events), ["SAFETY_BLOCK_RETRY"], "{channel:?}");
        let names_it = out.events.iter().any(|e| {
            matches!(e, PersistentEvent::ProviderWarning { message, .. }
            if message.contains("(category: cyber); that step was dropped"))
        });
        assert_eq!(names_it, message == SAFEGUARDS, "{channel:?}");
        assert_eq!(backend.safety_window_arms(), 0, "{channel:?} has no native window to leave");
        assert_eq!(tools.executed_calls().len(), 1, "{channel:?}");
        let requests = backend.recorded_requests();
        assert_eq!(requests.len(), 3, "{channel:?}");
        let sent = format!("{:?}", requests[2].messages);
        assert!(sent.contains("first result") && sent.contains("that step was discarded"), "{channel:?}: {sent}");
        assert!(!sent.contains("PARTIAL-BLOCKED-TEXT"), "{channel:?}: {sent}");
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_refusal_in_a_window_of_the_claude_sdk_moves_to_a_new_window_also_when_it_comes_as_an_answer() {
    use tokio::sync::Notify;
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (_tmp, backend, _tools, handle) = safety_handoff_fixture(
        "safety-answer",
        vec![
            refusal_script("PARTIAL-BLOCKED-TEXT", "refusal", None),
            FakeStepScript::text("continued").with_barriers(started.clone(), release.clone()),
        ],
    )
    .await;
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    assert_eq!(backend.safety_window_arms(), 1, "the refused answer stays in the native window");
    simulate_bridge_switch(&handle, "safety-answer-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!((out.status, out.assistant_text.as_str()), (RunStatus::Succeeded, "continued"));
    handle.shutdown().await.unwrap();
}

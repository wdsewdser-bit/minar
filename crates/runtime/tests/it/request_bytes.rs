//! Pins what the actor sends to a model. A provider finds its prompt cache by the exact bytes of
//! the prefix, so a change here makes every open session pay for its whole prompt once more.
//!
//! After an intended change run this test with `MINAR_UPDATE_FIXTURES=1` and review the diff.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use harness_runtime::{
    ActorCompactRequest, InputBoundary, SessionActorConfig, SessionActorHandle, ToolExecResult, TurnOutcome,
    TurnRequest,
};
use harness_types::features::ContextLimits;
use harness_types::rpc::CompactMode;
use harness_types::{
    CallId, HarnessFeatures, ModelEvent, PreparedRequest, RequestCapabilities, SessionId, WorkspaceId,
};
use serde_json::{json, Value};

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{one_provider_router, test_context_config};
use crate::support::open_store_with_session;

fn two_tool_calls() -> FakeStepScript {
    let call = |id: &str, name: &str, input: Value| {
        Ok(ModelEvent::ToolCall { call_id: CallId::new(id), name: name.into(), input })
    };
    FakeStepScript::from_events(vec![
        Ok(ModelEvent::ReasoningDelta { text: "Two files matter.".into() }),
        Ok(ModelEvent::TextDelta { text: "Reading both.".into() }),
        call("call-1", "read", json!({"path": "src/main.rs"})),
        call("call-2", "bash", json!({"cmd": "cargo test"})),
        Ok(ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None }),
    ])
}

fn digest(value: &impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(value).unwrap();
    format!("{} bytes, blake3 {}", bytes.len(), blake3::hash(&bytes).to_hex())
}

/// Message ids contain the clock and the process number; their order of appearance does not.
fn describe(request: &PreparedRequest, ids: &mut BTreeMap<String, String>) -> Value {
    let mut messages = serde_json::to_value(&request.messages).unwrap();
    for message in messages.as_array_mut().unwrap() {
        let id = message["id"].as_str().unwrap().to_owned();
        let next = format!("message-{}", ids.len() + 1);
        message["id"] = ids.entry(id).or_insert(next).clone().into();
    }
    json!({
        "step": request.step_id,
        "target": [request.provider_id, request.model_id, request.tier, request.thinking],
        "max_output_tokens": request.max_output_tokens,
        "system_layers": request.system_layers.iter().map(digest).collect::<Vec<_>>(),
        "tools_schema": digest(&request.tools_schema),
        "messages": messages,
    })
}

/// Two turns, a handoff to a new window, and one more turn.
async fn record_session(caps: RequestCapabilities, boundary: InputBoundary) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let (sid, wid) = (SessionId::new("pinned"), WorkspaceId::new("pinned-workspace"));
    let store = open_store_with_session(dir.path(), &root, &sid, &wid);
    let backend = Arc::new(FakeBackend::new(caps).with_input_boundary(boundary));
    backend.push_scripts([
        two_tool_calls(),
        FakeStepScript::text("Both read.\n<note kind=\"decision\" task=\"T1\">Keep the parser.</note>"),
        FakeStepScript::text("Second answer."),
        FakeStepScript::text("Third answer."),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_results([ToolExecResult::ok_readonly("fn main() {}"), ToolExecResult::ok_readonly("test result: ok")]);
    let config = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store)
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let actor = SessionActorHandle::spawn(config, backend.clone(), tools).unwrap();

    let mut first = TurnRequest::new("Check the parser.");
    first.system_layers = vec!["Project rule: keep it small.".into()];
    first.harness_notes = vec![("env".into(), "Windows".into())];
    let mut outcomes =
        vec![actor.submit_turn(first).await.unwrap(), actor.submit_turn(TurnRequest::new("Go on.")).await.unwrap()];
    actor
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    outcomes.push(actor.submit_turn(TurnRequest::new("And after the handoff?")).await.unwrap());
    actor.shutdown().await.unwrap();

    let mut ids = BTreeMap::new();
    let prefix = |outcome: &TurnOutcome| json!([outcome.epoch_no, outcome.prefix_blake3]);
    json!({
        "requests": backend.recorded_requests().iter().map(|r| describe(r, &mut ids)).collect::<Vec<_>>(),
        "epoch_and_prefix_hash_per_turn": outcomes.iter().map(prefix).collect::<Vec<_>>(),
    })
}

/// The description of the shell tool names the shells of the system it runs on, so the digests that
/// cover it are pinned for Windows, where the fixture was recorded. The messages are the same everywhere.
fn without_system_specific_digests(mut recorded: Value) -> Value {
    for session in recorded.as_object_mut().unwrap().values_mut() {
        session["epoch_and_prefix_hash_per_turn"].take();
        for request in session["requests"].as_array_mut().unwrap() {
            request["system_layers"].take();
            request["tools_schema"].take();
        }
    }
    recorded
}

#[tokio::test]
async fn requests_keep_their_bytes() {
    let recorded = json!({
        "api": record_session(RequestCapabilities::native_api(300), InputBoundary::Api).await,
        "claude_bridge": record_session(RequestCapabilities::claude_subscription(), InputBoundary::ClaudeSdk).await,
    });
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/requests.json");
    if std::env::var_os("MINAR_UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_string_pretty(&recorded).unwrap() + "\n").unwrap();
    }
    let pinned: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    if cfg!(windows) {
        assert_eq!(recorded, pinned);
    }
    assert_eq!(without_system_specific_digests(recorded), without_system_specific_digests(pinned));
}

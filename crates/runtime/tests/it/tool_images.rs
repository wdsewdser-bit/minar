//! Images that tools return.

use std::sync::Arc;

use harness_runtime::{ContextAssemblyConfig, SessionActorHandle, ToolExecResult, TurnRequest};
use harness_types::{CallId, HarnessFeatures, RequestCapabilities, SessionId, Tier};
use serde_json::json;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::agy_claude_router;
use crate::support::stored_config;

#[tokio::test]
async fn typed_tool_images_reach_followup_request_and_remain_blob_refs() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(3600)));
    let tools = Arc::new(FakeToolRunner::new());
    let blob = harness_types::BlobRef::from_bytes(b"screenshot bytes", "image/png");
    let mut result = ToolExecResult::ok_readonly("captured");
    result.images.push(harness_types::ToolImage {
        blob: blob.clone(),
        path: "saved.png".into(),
        width: 100,
        height: 50,
        drawn: None,
    });
    tools.push_result(result);
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId::new("shot"),
            "browser".into(),
            json!({"steps":[{"action":"screenshot"}]}),
        )]),
        FakeStepScript::text("I see the screenshot"),
        FakeStepScript::text("next"),
    ]);
    let config =
        stored_config(SessionId::new("sess-test"), HarnessFeatures::ultra_saver(), agy_claude_router(Tier::Med))
            .with_context_config(ContextAssemblyConfig::default());
    let actor = SessionActorHandle::spawn(config, backend.clone(), tools).unwrap();
    actor.submit_turn(TurnRequest::new("take screenshot")).await.unwrap();
    actor.submit_turn(TurnRequest::new("next turn")).await.unwrap();
    let requests = backend.recorded_requests();
    let has_image = |r: &harness_types::PreparedRequest| {
        r.messages.iter().flat_map(|m| &m.blocks).any(
            |b| matches!(b,harness_types::Block::ToolResult{images,..}if images.first().is_some_and(|i|i.blob==blob)),
        )
    };
    assert!(has_image(&requests[1]));
    assert!(has_image(&requests[2]));
    let history = serde_json::to_string(&requests[2].messages).unwrap();
    assert!(history.contains(&blob.blake3));
    assert!(!history.contains("base64"));
    actor.shutdown().await.unwrap();
}

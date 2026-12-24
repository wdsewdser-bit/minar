//! Questions to a stronger model beside the main line.

use std::sync::Arc;

use harness_runtime::{ContextAssemblyConfig, SessionActorHandle, TurnRequest};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::{
    CallId, HarnessFeatures, ModelSelector, OverrideDuration, ProviderError, SessionId, ThinkingLevel, Tier,
};
use serde_json::json;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::agy_claude_router;
use crate::support::scripted::ConsultBackend;
use crate::support::stored_config;

fn consult_selector() -> ModelSelector {
    ModelSelector { tier: Some(Tier::High), explicit_model: None, thinking: None, duration: OverrideDuration::Turn }
}

async fn consult_fixture(backend: Arc<ConsultBackend>, store: Option<Arc<harness_store::Store>>) -> SessionActorHandle {
    let mut cfg =
        stored_config(SessionId("consult-test".into()), HarnessFeatures::default(), agy_claude_router(Tier::Med))
            .with_context_config(
                ContextAssemblyConfig::new("main system prefix")
                    .with_model_window(200_000)
                    .with_auto_handoff_on_force(false),
            )
            .with_estimated_window_tokens(12_000);
    if let Some(store) = store {
        cfg = cfg.with_store(store);
    }
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    for i in 0..7 {
        backend.0.push_script(FakeStepScript::text_with_cache_read("warm reply", 10_000));
        let input = format!("marker-{i}-end {}", "history word ".repeat(400));
        assert_eq!(handle.submit_turn(TurnRequest::new(input)).await.unwrap().status, RunStatus::Succeeded);
    }
    handle
}

#[tokio::test]
async fn shadow_consult_appends_advice_and_keeps_the_main_route() {
    use harness_store::{CreateSessionRequest, Store, StoreConfig};
    use harness_types::{Block, EventId, WorkspaceId};
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(StoreConfig::new(temp.path().join("store"))).unwrap());
    store
        .write_with(|tx, _| {
            tx.execute("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','ws','ws',0)", [])?;
            Ok(())
        })
        .unwrap();
    store
        .create_session(CreateSessionRequest {
            session_id: SessionId("consult-test".into()),
            workspace_id: WorkspaceId("ws".into()),
            title: "Consult test".into(),
            baseline_tier: Tier::Med,
            backend_id: "agy".into(),
            model_id: "4h".into(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1,
            event_id: EventId("evt-consult-test".into()),
            command: None,
        })
        .unwrap();
    let backend = Arc::new(ConsultBackend(FakeBackend::default()));
    let actor = consult_fixture(backend.clone(), Some(store.clone())).await;
    backend.0.push_scripts([
        FakeStepScript::text_with_cache_read("distinct advice", 10),
        FakeStepScript::tool_calls(vec![(CallId("consult-main-tool".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::text_with_cache_read("main answer", 10_000),
    ]);
    let out = actor.submit_turn(TurnRequest::new("latest task").with_override(consult_selector())).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(out.assistant_text, "main answer");
    assert_eq!(out.steps_executed, 2);
    assert_eq!(out.effective_target.model_id, "4h");
    let requests = backend.0.recorded_requests();
    assert_eq!(requests.len(), 10);
    let (advice, main, next) = (&requests[7], &requests[8], &requests[9]);
    assert_eq!((advice.provider_id.as_str(), advice.model_id.as_str()), ("claude", "opus"));
    assert!(advice.step_id.0.starts_with("shadow-consult:"));
    assert_eq!(advice.messages.len(), 1);
    assert_eq!(advice.tools_schema["tools"], json!([]));
    let Block::Text { text } = &advice.messages[0].blocks[0] else { panic!("expected text-only request") };
    assert!(text.contains("latest task") && text.contains("marker-6-end"));
    assert!(!text.contains("marker-0-end"));
    assert!(text.len() < 9000);
    for request in [main, next] {
        assert_eq!((request.provider_id.as_str(), request.model_id.as_str()), ("agy", "4h"));
        assert_eq!(request.thinking, ThinkingLevel::Medium);
    }
    assert!(main.messages.iter().any(|message| message
        .blocks
        .iter()
        .any(|block| matches!(block, Block::Text { text } if text.contains("marker-0-end")))));
    assert!(matches!(&main.messages.last().unwrap().blocks[0], Block::HarnessNote { source, text }
        if source == "shadow_consult" && text.contains("claude / opus") && text.contains("distinct advice")));
    assert_eq!(&next.messages[..main.messages.len()], main.messages.as_slice());
    assert!(!advice.system_layers.iter().any(|layer| layer.contains("main system prefix")));
    assert!(out.cache_downgrades.is_empty());
    store
        .read_with(|db| {
            let consult = db.query_row(
                "SELECT purpose, json_extract(native_json,'$.consult_model'), cache_read FROM usage
             WHERE request_key=?1 AND json_extract(native_json,'$.shadow_consult')=1",
                [advice.step_id.as_str()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, u64>(2)?)),
            )?;
            assert_eq!(consult, ("prefetch".to_owned(), "opus".to_owned(), 10));
            let main = db.query_row(
                "SELECT count(*), sum(cache_read) FROM usage WHERE run_id=?1 AND purpose='main'",
                [out.run_id.as_str()],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
            )?;
            assert_eq!(main, (2, 10_000));
            Ok(())
        })
        .unwrap();
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn shadow_consult_error_falls_back_to_in_place() {
    let backend = Arc::new(ConsultBackend(FakeBackend::default()));
    let actor = consult_fixture(backend.clone(), None).await;
    backend.0.push_scripts([
        FakeStepScript::error(ProviderError::Transport { message: "consult offline".into(), retryable: false }),
        FakeStepScript::text("fallback answer"),
    ]);
    let out = actor.submit_turn(TurnRequest::new("fallback task").with_override(consult_selector())).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(out.assistant_text, "fallback answer");
    assert_eq!(out.steps_executed, 1);
    assert!(out.events.iter().any(|event| matches!(event, PersistentEvent::ProviderWarning { code, message }
        if code == "SHADOW_CONSULT_FALLBACK" && message.contains("consult offline"))));
    let requests = backend.0.recorded_requests();
    assert_eq!(requests.len(), 9);
    assert_eq!((requests[8].provider_id.as_str(), requests[8].model_id.as_str()), ("claude", "opus"));
    assert!(!serde_json::to_string(&requests[8].messages).unwrap().contains("shadow_consult"));
    actor.shutdown().await.unwrap();
}

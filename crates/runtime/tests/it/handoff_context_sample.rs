//! 窗口占用以单请求快照为准，累加用量和失败回合都不能覆盖它。
//! Window occupancy follows the single-request snapshot, even for summed usage and failed turns.
use std::sync::Arc;

use harness_runtime::*;
use harness_types::*;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::stored_config;

fn router() -> TierRouterConfig {
    let provider = ProviderId("claude".to_string());
    TierRouterConfig {
        session_id: SessionId("sess-sample".to_string()),
        baseline_tier: Tier::Med,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::Med,
            primary: TierBindingTarget {
                provider_id: provider.clone(),
                model_id: "sonnet".to_string(),
                default_thinking: ThinkingLevel::High,
            },
            fallback: None,
        }],
        enabled_pool: vec![ModelPoolItem {
            provider_id: provider,
            model_id: "sonnet".to_string(),
            alias: "claude/sonnet".to_string(),
            default_thinking: ThinkingLevel::High,
            supports_vision: true,
            context_window: 1_000_000,
            max_output_tokens: 16_384,
        }],
    }
}

fn usage() -> ModelEvent {
    ModelEvent::Usage { usage: TokenUsage { input_tokens: 8_000_000, ..Default::default() } }
}

async fn occupancy(events: Vec<Result<ModelEvent, ProviderError>>) -> u64 {
    let backend = Arc::new(FakeBackend::default());
    let mut script = FakeStepScript::text("done");
    script.events = events;
    backend.push_scripts([script]);
    // 只看记录到的占用，不让强制换窗清掉它 / Inspect the recorded size without forced handoff clearing it.
    let mut context = ContextAssemblyConfig::default();
    context.auto_handoff_on_force = false;
    let config = stored_config(SessionId("sess-sample".into()), HarnessFeatures::ultra_saver(), router())
        .with_context_config(context);
    let actor = SessionActorHandle::spawn(config, backend, Arc::new(FakeToolRunner::new())).unwrap();
    let _ = actor.submit_turn(TurnRequest::new("work")).await;
    let used =
        actor.context_snapshot().await.unwrap().last_canonical_input_usage.expect("reported usage").total_input_tokens;
    actor.shutdown().await.unwrap();
    used
}

#[tokio::test]
async fn summed_turn_usage_does_not_replace_the_last_request_sample() {
    let used = occupancy(vec![
        Ok(ModelEvent::ContextSnapshot { input_tokens: 400_000 }),
        Ok(ModelEvent::ContextSnapshot { input_tokens: 490_000 }),
        Ok(usage()),
        Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
    ])
    .await;
    assert_eq!(used, 490_000);
}

#[tokio::test]
async fn failed_turn_keeps_the_last_request_sample() {
    let used = occupancy(vec![
        Ok(ModelEvent::ContextSnapshot { input_tokens: 490_000 }),
        Ok(ModelEvent::ContextSnapshot { input_tokens: 0 }),
        Err(ProviderError::Protocol { message: "out of usage credits".into() }),
    ])
    .await;
    assert_eq!(used, 490_000);
}

// A later step that fails before reporting usage (e.g. repeated gateway 502) must not erase the
// provider-reported size measured by an earlier request of the same turn.
#[tokio::test]
async fn failed_step_after_measured_step_keeps_reported_window_size() {
    let backend = Arc::new(FakeBackend::default());
    let mut first = FakeStepScript::tool_calls(vec![(CallId("c1".into()), "read".into(), serde_json::json!({}))]);
    first.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens: 174_939 }));
    let mut second = FakeStepScript::text("never");
    second.events = vec![Err(ProviderError::Protocol { message: "502 bad gateway".into() })];
    backend.push_scripts([first, second]);
    let mut context = ContextAssemblyConfig::default();
    context.auto_handoff_on_force = false;
    let config = stored_config(SessionId("sess-sample".into()), HarnessFeatures::ultra_saver(), router())
        .with_context_config(context);
    let actor = SessionActorHandle::spawn(config, backend, Arc::new(FakeToolRunner::new())).unwrap();
    let out = actor.submit_turn(TurnRequest::new("work")).await;
    assert!(!matches!(&out, Ok(o) if o.status == events::RunStatus::Succeeded), "second step must fail");
    let snap = actor.context_snapshot().await.unwrap();
    assert_eq!(snap.last_canonical_input_usage.expect("reported usage kept").total_input_tokens, 174_939);
    assert_eq!(snap.window_usage_source, WindowUsageSource::ReportedCanonical);
    actor.shutdown().await.unwrap();
}

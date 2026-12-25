//! Model-managed windows force only past the limit.
use harness_context::HandoffAction;
use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_types::{HarnessFeatures, RequestCapabilities};

use crate::support::stored_config;

#[test]
fn model_managed_window_forces_only_at_the_limit() {
    let engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::claude_subscription();
    let features = HarnessFeatures::default();
    let decide = |tokens| engine.evaluate_handoff(tokens, &features, &caps, None);
    let limit = decide(1).effective_limit;
    let near = decide(limit * 95 / 100);
    assert!(matches!(near.action, HandoffAction::ForceHandoff { .. }));
    assert_eq!(engine.soften_for_model_managed(near, &features, &caps, None).action, HandoffAction::Urge);
    assert!(matches!(
        engine.soften_for_model_managed(decide(limit), &features, &caps, None).action,
        HandoffAction::ForceHandoff { .. }
    ));
}

#[test]
fn review_cache_expiry_survives_force_threshold_overlap() {
    use harness_context::HandoffReason;
    let engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::claude_subscription();
    let features = HarnessFeatures::default();
    let limit = engine.evaluate_handoff(0, &features, &caps, None).effective_limit;
    let idle = Some(caps.cache_ttl_secs + 1);
    for ratio in [26, 95] {
        let decision = engine.evaluate_handoff(limit * ratio / 100, &features, &caps, idle);
        assert_eq!(
            engine.soften_for_model_managed(decision, &features, &caps, idle).action,
            HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired },
            "expired cache at {ratio}%"
        );
    }
}

#[tokio::test]
async fn review_running_background_work_defers_handoff_at_end_and_next_start() {
    use crate::fake::{FakeBackend, FakeStepScript};
    use harness_runtime::actor::{BoxFuture, ModelStream, ToolExecResult};
    use harness_runtime::{RuntimeBackend, SessionActorHandle, TierRouterConfig, ToolRunner, TurnRequest};
    use harness_types::{
        CallId, ModelEvent, PreparedRequest, ProviderError, ProviderId, SessionId, ThinkingLevel, Tier,
        TierBindingInfo, TierBindingTarget,
    };
    use serde_json::Value;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::sync::CancellationToken;

    struct Backend(FakeBackend);
    impl RuntimeBackend for Backend {
        fn capabilities(&self) -> RequestCapabilities {
            RequestCapabilities::claude_subscription()
        }
        fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<harness_types::ChannelKind> {
            Some(harness_types::ChannelKind::ClaudeSdk)
        }
        fn run_step(
            &self,
            req: PreparedRequest,
            cancel: CancellationToken,
        ) -> BoxFuture<Result<ModelStream, ProviderError>> {
            self.0.run_step(req, cancel)
        }
    }
    struct Tools(AtomicBool);
    impl ToolRunner for Tools {
        fn has_background_work(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
        fn execute(&self, _: CallId, _: String, _: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
            Box::pin(async { panic!("no tool expected") })
        }
    }
    let sid = SessionId::new("review-bg");
    let router = TierRouterConfig {
        session_id: sid.clone(),
        baseline_tier: Tier::Med,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::Med,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("claude-bridge"),
                model_id: "one".into(),
                default_thinking: ThinkingLevel::Medium,
            },
            fallback: None,
        }],
        enabled_pool: vec![],
    };
    let backend = Arc::new(Backend(FakeBackend::new(RequestCapabilities::claude_subscription())));
    let mut high = FakeStepScript::text("high usage");
    high.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens: 500_000 }));
    for _ in 0..3 {
        backend.0.push_scripts([high.clone()]);
    }
    let tools = Arc::new(Tools(AtomicBool::new(true)));
    let actor = SessionActorHandle::spawn(
        stored_config(sid, HarnessFeatures::default(), router).with_context_config(ContextAssemblyConfig::default()),
        backend,
        tools.clone(),
    )
    .unwrap();
    let initial = actor.context_snapshot().await.unwrap().epoch_no;
    actor.submit_turn(TurnRequest::new("first")).await.unwrap();
    let end = actor.context_snapshot().await.unwrap().epoch_no;
    actor.submit_turn(TurnRequest::new("second")).await.unwrap();
    let next = actor.context_snapshot().await.unwrap().epoch_no;
    tools.0.store(false, Ordering::Release);
    actor.submit_turn(TurnRequest::new("settled")).await.unwrap();
    let settled = actor.context_snapshot().await.unwrap().epoch_no;
    actor.shutdown().await.unwrap();
    assert_eq!((end, next), (initial, initial));
    assert!(settled > initial);
}

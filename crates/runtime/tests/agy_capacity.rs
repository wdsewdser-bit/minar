//! 模型容量与字节上限交接 / Model capacity and byte-limit handoff.
use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_types::{HarnessFeatures, RequestCapabilities};
use harness_context::HandoffAction;
#[test]
fn agy_handoff_uses_model_capacity_and_leaves_headroom() {
    let mut engine=TowerEngine::new(ContextAssemblyConfig::default());
    let caps=RequestCapabilities::agy_cli(); let features=HarnessFeatures::default();
    engine.update_model_context(Some(512_000),0);
    let large=engine.evaluate_handoff(200_000,&features,&caps,None);
    engine.update_model_context(Some(256_000),0);
    let small=engine.evaluate_handoff(200_000,&features,&caps,None);
    assert!(large.effective_limit>small.effective_limit);
    assert!(!matches!(large.action,HandoffAction::ForceHandoff{..}));
    assert!(matches!(small.action,HandoffAction::ForceHandoff{..}));
    engine.update_model_context(Some(512_000),20*1024*1024);
    assert!(matches!(engine.evaluate_handoff(1,&features,&caps,None).action,HandoffAction::ForceHandoff{..}));
    engine.update_model_context(None, u64::MAX);
    assert_eq!(engine.config().model_window,200_000);
    assert!(!matches!(engine.evaluate_handoff(1,&features,&caps,None).action,HandoffAction::ForceHandoff{..}));
    engine.update_model_context(Some(0),0);
    assert_eq!(engine.config().model_window,200_000);
}

#[test]
fn handoff_advice_jitter_disable_and_new_epoch_reset() {
    let mut engine=TowerEngine::new(ContextAssemblyConfig::default());
    let caps=RequestCapabilities::agy_cli();let mut features=HarnessFeatures::default();
    engine.update_model_context(Some(256_000),0);
    for (tokens,expected) in [(110_000,Some("hint")),(110_000,None),(1,None),(110_000,None),(145_000,Some("urge")),(145_000,None)] {
        let decision=engine.evaluate_handoff(tokens,&features,&caps,None);
        let event=engine.advise_handoff(&decision);
        if let Some(level)=expected {assert!(matches!(event,Some(harness_types::PersistentEvent::ContextHandoffAdvised{level:l,..}) if l==level));}
        else {assert!(event.is_none());}
    }
    engine.execute_handoff(&features,&[],harness_context::HandoffReason::ForceThreshold);
    assert_eq!(engine.state().handoff_advice_level,0);assert!(engine.state().handoff_advice_prompt.is_none());
    let hint=engine.evaluate_handoff(110_000,&features,&caps,None);assert!(engine.advise_handoff(&hint).is_some());
    features.enable_skeletal_handoff=false;
    let disabled=engine.evaluate_handoff(145_000,&features,&caps,None);assert!(engine.advise_handoff(&disabled).is_none());
}

#[tokio::test]
async fn actor_refreshes_context_from_the_routed_model() {
    use std::sync::Arc;
    use harness_runtime::{fake::{FakeBackend, FakeStepScript, FakeToolRunner}, RuntimeBackend, SessionActorHandle, SessionActorConfig, TierRouterConfig, TurnRequest};
    use harness_types::{PreparedRequest, ProviderError, ProviderId, SessionId, Tier, ThinkingLevel, TierBindingInfo, TierBindingTarget, ModelEvent, TokenUsage};
    use harness_runtime::actor::{BoxFuture, ModelStream};
    use tokio_util::sync::CancellationToken;
    struct Backend(FakeBackend);
    impl RuntimeBackend for Backend {
        fn capabilities(&self)->RequestCapabilities { RequestCapabilities::agy_cli() }
        fn context_window_for(&self, _provider:&ProviderId, model:&str)->Option<u64> {
            Some(if model=="large" {512_000} else {256_000})
        }
        fn run_step(&self, req:PreparedRequest, cancel:CancellationToken)->BoxFuture<Result<ModelStream,ProviderError>> {
            self.0.run_step(req,cancel)
        }
    }
    let mut limits=Vec::new();
    for model in ["large","small"] {
        let sid=SessionId::new(model);
        let router=TierRouterConfig {session_id:sid.clone(),baseline_tier:Tier::Med,
            tier_bindings:vec![TierBindingInfo {tier:Tier::Med,primary:TierBindingTarget {provider_id:ProviderId::new("agy"),model_id:model.into(),default_thinking:ThinkingLevel::Medium},fallback:None}],enabled_pool:vec![]};
        let fake=FakeBackend::new(RequestCapabilities::agy_cli());
        let mut script=FakeStepScript::text("ok");
        script.events.insert(1,Ok(ModelEvent::Usage {usage:TokenUsage {input_tokens:200_000,..Default::default()}}));
        fake.push_scripts([script]);
        let mut context=ContextAssemblyConfig::default();context.auto_handoff_on_force=false;
        let cfg=SessionActorConfig::new(sid,HarnessFeatures::default(),router).with_context_config(context);
        let actor=SessionActorHandle::spawn(cfg,Arc::new(Backend(fake)),Arc::new(FakeToolRunner::new())).unwrap();
        let outcome=actor.submit_turn(TurnRequest::new("short input")).await.unwrap();
        let decision=outcome.handoff_decision.unwrap();
        limits.push(decision.effective_limit);
        assert_eq!(matches!(decision.action,HandoffAction::ForceHandoff{..}),model=="small");
        actor.shutdown().await.unwrap();
    }
    assert!(limits[0]>limits[1]);
}


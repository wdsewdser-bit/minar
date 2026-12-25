//! Model-managed windows force only past the limit.
use crate::fake::{FakeBackend, FakeStepScript};
use crate::support::{add_session, temp_store};
use harness_context::HandoffAction;
use harness_runtime::actor::{BoxFuture, ModelStream, ToolExecResult};
use harness_runtime::{
    ContextAssemblyConfig, RuntimeBackend, SessionActorConfig, SessionActorHandle, TierRouterConfig, ToolRunner,
    TowerEngine, TurnRequest,
};
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::Store;
use harness_types::{
    CallId, ChannelKind, HarnessFeatures, ModelEvent, PreparedRequest, ProviderError, ProviderId, RequestCapabilities,
    SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, WorkspaceId,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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

struct Backend {
    model: FakeBackend,
    channel: ChannelKind,
}

impl Backend {
    /// Every answer of the model fills this many tokens of its window.
    fn new(channel: ChannelKind, input_tokens: u64) -> Arc<Self> {
        let model = FakeBackend::new(RequestCapabilities::claude_subscription());
        let mut answer = FakeStepScript::text("done");
        answer.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens }));
        model.push_scripts([answer.clone(), answer.clone(), answer]);
        Arc::new(Self { model, channel })
    }
}

impl RuntimeBackend for Backend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::claude_subscription()
    }
    fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<ChannelKind> {
        Some(self.channel)
    }
    fn run_step(
        &self,
        req: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.model.run_step(req, cancel)
    }
}

/// Runs no tool. The flag says whether something of the session works in the background.
struct Tools(AtomicBool);

impl ToolRunner for Tools {
    fn has_background_work(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn execute(&self, _: CallId, _: String, _: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
        Box::pin(async { panic!("no tool expected") })
    }
}

fn config(session: &str) -> (SessionActorConfig, Arc<Store>) {
    let (sid, workspace) = (SessionId::new(session), WorkspaceId::new("workspace"));
    let store = temp_store(&workspace);
    add_session(&store, &sid, &workspace);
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
    let config = SessionActorConfig::new(sid, HarnessFeatures::default(), router)
        .with_store(Arc::clone(&store))
        .with_context_config(ContextAssemblyConfig::default());
    (config, store)
}

#[tokio::test]
async fn review_running_background_work_defers_handoff_at_end_and_next_start() {
    let tools = Arc::new(Tools(AtomicBool::new(true)));
    let backend = Backend::new(ChannelKind::ClaudeSdk, 500_000);
    let actor = SessionActorHandle::spawn(config("review-bg").0, backend, tools.clone()).unwrap();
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

#[tokio::test]
async fn only_a_run_that_can_open_a_window_itself_waits_until_its_window_is_full() {
    let caps = RequestCapabilities::claude_subscription();
    let engine = TowerEngine::new(ContextAssemblyConfig::default());
    let limit = engine.evaluate_handoff(1, &HarnessFeatures::default(), &caps, None).effective_limit;
    for (channel, waits) in [(ChannelKind::ClaudeSdk, true), (ChannelKind::ClaudeInteractive, false)] {
        let (config, store) = config("switched");
        // The last run went over the Claude SDK. The user has changed the channel since.
        let enabled = json!({"enabled": true, "transport": "sdk"});
        store
            .write_with(move |tx, _| {
                append_in_tx(
                    tx,
                    &NewEvent {
                        event_id: "mode",
                        stream_id: "switched",
                        kind: "context.bridge_handoff_mode",
                        at_ms: 1,
                        operation_id: None,
                        run_id: None,
                        payload: &enabled,
                    },
                )
            })
            .unwrap();
        let tools = Arc::new(Tools(AtomicBool::new(false)));
        let actor = SessionActorHandle::spawn(config, Backend::new(channel, limit * 95 / 100), tools).unwrap();
        let before = actor.context_snapshot().await.unwrap().epoch_no;
        actor.submit_turn(TurnRequest::new("first")).await.unwrap();
        let after = actor.context_snapshot().await.unwrap().epoch_no;
        actor.shutdown().await.unwrap();
        assert_eq!(after == before, waits, "{channel:?}");
    }
}

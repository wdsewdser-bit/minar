//! Model-managed windows force only past the limit.
use crate::fake::{FakeBackend, FakeStepScript};
use crate::support::scripted::BarrierToolRunner;
use crate::support::{add_session, temp_store};
use harness_context::HandoffAction;
use harness_runtime::actor::{BoxFuture, ModelStream, ToolExecResult};
use harness_runtime::{
    ContextAssemblyConfig, InputDisposition, InputPolicy, RuntimeBackend, SessionActorConfig, SessionActorHandle,
    TierRouterConfig, ToolRunner, TowerEngine, TurnRequest, WindowBoundary, WindowVerdict,
};
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::Store;
use harness_types::{
    CallId, ChannelKind, HarnessFeatures, ModelEvent, PreparedRequest, ProviderError, ProviderId, RequestCapabilities,
    RunId, SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, WorkspaceId,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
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
        Self::answers(channel, &[input_tokens; 3])
    }
    /// One answer of the model for each of these fillings of its window.
    fn answers(channel: ChannelKind, input_tokens: &[u64]) -> Arc<Self> {
        let model = FakeBackend::new(RequestCapabilities::claude_subscription());
        model.push_scripts(input_tokens.iter().map(|&input_tokens| {
            let mut answer = FakeStepScript::text("done");
            answer.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens }));
            answer
        }));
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

/// The first turn may have left its full window at its end. Then the second one begins in that new window.
#[tokio::test]
async fn a_turn_that_brings_the_first_message_of_a_new_window_begins_in_one() {
    let caps = RequestCapabilities::claude_subscription();
    let engine = TowerEngine::new(ContextAssemblyConfig::default());
    let limit = engine.evaluate_handoff(1, &HarnessFeatures::default(), &caps, None).effective_limit;
    for (percent, changed_at_the_end) in [(50, 0), (95, 1)] {
        let backend = Backend::answers(ChannelKind::Responses, &[limit * percent / 100, 1]);
        let tools = Arc::new(Tools(AtomicBool::new(false)));
        let actor = SessionActorHandle::spawn(config("continued").0, backend.clone(), tools).unwrap();
        let start = actor.context_snapshot().await.unwrap().epoch_no;
        actor.submit_turn(TurnRequest::new("FIRST_INPUT")).await.unwrap();
        let between = actor.context_snapshot().await.unwrap().epoch_no;
        let next = TurnRequest { new_window: Some("NEW_WINDOW".into()), ..TurnRequest::new("NEXT_INPUT") };
        actor.submit_turn(next).await.unwrap();
        let end = actor.context_snapshot().await.unwrap().epoch_no;
        actor.shutdown().await.unwrap();
        assert_eq!((between - start, end - start), (changed_at_the_end, 1), "{percent} %");
        let sent = serde_json::to_string(&backend.model.recorded_requests()[1].messages).unwrap();
        for part in ["NEXT_INPUT", "NEW_WINDOW"] {
            assert_eq!(sent.matches(part).count(), 1, "{percent} %: {part} in {sent}");
        }
    }
}

/// The model asks for a new window with its tool call, and the controller allows it after the batch.
struct AsksForWindow(BarrierToolRunner);

impl ToolRunner for AsksForWindow {
    fn execute(
        &self,
        call: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        self.0.execute(call, name, input, cancel)
    }
    fn window_boundary(&self, _: &RunId, _: WindowBoundary) -> BoxFuture<Option<WindowVerdict>> {
        Box::pin(async { Some(WindowVerdict::Switch) })
    }
    fn window_switched(&self, _: &RunId, _: Vec<(String, Value)>) -> BoxFuture<Option<String>> {
        Box::pin(async { Some("NEW_WINDOW".to_owned()) })
    }
}

/// While the model asks for a new window, an input arrives: with a policy it is a message, without one a notice. The
/// model has to read it in the new window.
async fn the_input_is_read_in_the_new_window(config: SessionActorConfig, policy: Option<InputPolicy>) {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let asks = BarrierToolRunner::new(started.clone(), release.clone(), ToolExecResult::ok_readonly("asked"));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("switch"), "context".into(), json!({"action":"new"}))]),
        FakeStepScript::text("done"),
    ]);
    let actor = SessionActorHandle::spawn(config, backend.clone(), Arc::new(AsksForWindow(asks))).unwrap();
    let run = actor.submit_turn_channel(TurnRequest::new("long task")).await.unwrap();
    started.notified().await;
    let input = TurnRequest::new("NEXT_INPUT");
    let next_run = match policy {
        Some(policy) => {
            let (disposition, prepare, next) = actor.admit_turn(input.clone(), policy).await.unwrap();
            release.notify_one();
            (disposition.await.unwrap() == InputDisposition::Prepare).then(|| {
                prepare.send(input).unwrap();
                next
            })
        }
        None => {
            let next = actor.submit_turn_channel(input).await.unwrap();
            release.notify_one();
            Some(next)
        }
    };
    run.await.unwrap().unwrap();
    if let Some(next) = next_run {
        next.await.unwrap().unwrap();
    }
    actor.shutdown().await.unwrap();

    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 2, "one before the batch and one after it");
    let sent = serde_json::to_string(&requests[1].messages).unwrap();
    let (window, input) = (sent.find("NEW_WINDOW"), sent.find("NEXT_INPUT"));
    assert!(window.is_some() && window < input, "{sent}");
}

#[tokio::test]
async fn a_queued_notice_does_not_take_away_the_window_that_the_model_asked_for() {
    the_input_is_read_in_the_new_window(config("notice").0, None).await;
}

#[tokio::test]
async fn a_steer_does_not_take_away_the_window_that_the_model_asked_for() {
    the_input_is_read_in_the_new_window(config("steer").0, Some(InputPolicy::Steer)).await;
}

/// Its message goes out with the next step of the same run.
#[tokio::test]
async fn a_message_to_a_child_does_not_take_away_the_window_that_it_asked_for() {
    let child = config("child").0.with_in_turn_rollovers(2, None, json!({"tools":[]}));
    the_input_is_read_in_the_new_window(child, Some(InputPolicy::Queue)).await;
}

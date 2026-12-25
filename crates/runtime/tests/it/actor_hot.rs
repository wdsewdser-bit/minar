//! An actor that hands its session over to a new process.

use std::collections::VecDeque;
use std::fs;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use harness_runtime::actor::{ActorHandoff, ModelStream};
use harness_runtime::{RuntimeError, SessionActorConfig, SessionActorHandle, ToolExecResult, TurnRequest};
use harness_types::events::RunStatus;
use harness_types::{
    Block, CallId, ChannelKind, HarnessFeatures, ModelEvent, ModelSelector, NativeItem, OverrideDuration,
    ProviderError, ProviderId, RequestCapabilities, Role, SessionId, Tier, TokenUsage, WorkspaceId,
};
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, one_provider_router};
use crate::support::scripted::spawn_actor;
use crate::support::{open_store_with_session, stored_config};

struct Suffix(VecDeque<ModelEvent>);
impl futures_core::Stream for Suffix {
    type Item = Result<ModelEvent, ProviderError>;
    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front().map(Ok))
    }
}
fn suffix(events: Vec<ModelEvent>) -> ModelStream {
    Box::pin(Suffix(events.into()))
}
fn text(t: &str) -> ModelEvent {
    ModelEvent::TextDelta { text: t.into() }
}
fn end() -> ModelEvent {
    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }
}
fn fence(id: u64) -> ModelEvent {
    ModelEvent::NativeItemCaptured {
        item: NativeItem {
            backend: "claude-bridge".into(),
            kind: "keeper_fence".into(),
            payload: json!({"deploy_id":id, "native_id":"fixture-native"}),
        },
    }
}
async fn checkpoint(actor: &SessionActorHandle, id: u64) -> ActorHandoff {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(point)) = actor.hot_snapshot(id).await {
                return point;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fence consumed by host step")
}

#[tokio::test]
async fn hot_actor_attaches_same_step_without_resubmitting_or_repeating_tools() {
    let old_backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    let runner = Arc::new(FakeToolRunner::new());
    old_backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("once".into()), "write".into(), json!({"synthetic":true}))]),
        FakeStepScript::from_events(vec![
            Ok(text("before/")),
            Ok(ModelEvent::Usage { usage: TokenUsage { input_tokens: 40, output_tokens: 3, ..Default::default() } }),
            Ok(fence(42)),
            Ok(text("must-not-read")),
            Ok(end()),
        ]),
    ]);
    let actor = spawn_actor(Tier::High, HarnessFeatures::default(), old_backend.clone(), runner.clone());
    let old_reply = actor.submit_turn_channel(TurnRequest::new("synthetic")).await.unwrap();
    let state = checkpoint(&actor, 42).await;
    let run = state.run_id().clone();
    assert_eq!(state.step_id(), &old_backend.recorded_requests()[1].step_id);
    assert!(matches!(actor.hot_snapshot(43).await, Err(RuntimeError::SessionBusy)));
    let bytes = serde_json::to_vec(&state).unwrap();
    actor.hot_detach(42).await.unwrap();
    assert!(old_reply.await.is_err());
    actor.shutdown().await.unwrap();

    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    let fresh = spawn_actor(Tier::High, HarnessFeatures::default(), backend.clone(), runner.clone());
    let saved: ActorHandoff = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved.backend["native_id"], "fixture-native");
    let control = saved.new_input_control();
    let rx =
        fresh.hot_attach(saved, suffix(vec![text("after"), end()]), CancellationToken::new(), control).await.unwrap();
    let out = rx.await.unwrap().unwrap();
    assert_eq!(out.run_id, run);
    assert_eq!(out.steps_executed, 2);
    assert_eq!(out.assistant_text, "before/after");
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(runner.executed_calls().len(), 1);
    assert!(backend.recorded_requests().is_empty());
    fresh.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_actor_cancelled_rendezvous_releases_early_and_late_fences() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    backend.push_script(
        FakeStepScript::from_events(vec![Ok(fence(10)), Ok(text("one")), Ok(fence(11)), Ok(text("two")), Ok(end())])
            .with_barriers(started.clone(), resume.clone()),
    );
    let actor = spawn_actor(Tier::High, HarnessFeatures::default(), backend, Arc::new(FakeToolRunner::new()));
    let step_started = started.notified();
    tokio::pin!(step_started);
    step_started.as_mut().enable();
    let rx = actor.submit_turn_channel(TurnRequest::new("fixture")).await.unwrap();
    step_started.await;
    assert!(matches!(actor.hot_snapshot(10).await, Err(RuntimeError::SessionBusy)));
    actor.hot_release(10).await.unwrap(); // abort arrived before the stdout marker
    resume.notify_one();
    checkpoint(&actor, 11).await;
    actor.hot_release(11).await.unwrap(); // abort arrived after the stdout marker
    assert_eq!(rx.await.unwrap().unwrap().assistant_text, "onetwo");
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_actor_pending_once_applies_only_to_the_real_next_step() {
    let old = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    old.push_script(FakeStepScript::from_events(vec![Ok(fence(8)), Ok(end())]));
    let runner = Arc::new(FakeToolRunner::new());
    let actor = spawn_actor(Tier::High, HarnessFeatures::default(), old, runner.clone());
    let _on_old_process = actor.submit_turn_channel(TurnRequest::new("fixture")).await.unwrap();
    checkpoint(&actor, 8).await;
    actor
        .set_effort(ModelSelector {
            tier: Some(Tier::XHigh),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Once,
        })
        .await
        .unwrap();
    let saved = checkpoint(&actor, 8).await;
    actor.hot_detach(8).await.unwrap();
    actor.shutdown().await.unwrap();
    let new = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    new.push_script(FakeStepScript::text("ok"));
    let fresh = spawn_actor(Tier::High, HarnessFeatures::default(), new.clone(), runner.clone());
    let input = saved.new_input_control();
    let result = fresh
        .hot_attach(
            saved,
            suffix(vec![
                ModelEvent::ToolCall { call_id: CallId("read-once".into()), name: "read".into(), input: json!({}) },
                ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
            ]),
            CancellationToken::new(),
            input,
        )
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.steps_executed, 2);
    assert_eq!(new.recorded_requests().len(), 1, "the resumed step uses only the old stream");
    assert_eq!(new.recorded_requests()[0].tier, Tier::XHigh);
    assert_eq!(result.post_turn_target.tier, Tier::High);
    assert_eq!(runner.executed_calls().len(), 1);
    fresh.shutdown().await.unwrap();
}

/// Synthetic host binds one provider kind to this actor; no credentials, network or clock races.
struct NativeBackend(FakeBackend);
impl harness_runtime::RuntimeBackend for NativeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<ChannelKind> {
        Some(ChannelKind::ChatGpt)
    }
    fn run_step(
        &self,
        r: harness_types::PreparedRequest,
        c: CancellationToken,
    ) -> harness_runtime::actor::BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(r, c)
    }
}
struct ManagedTools(FakeToolRunner);
impl harness_runtime::ToolRunner for ManagedTools {
    fn hot_deploy_tool_schema(&self) -> Option<serde_json::Value> {
        Some(json!({"name":"deploy_hot","input_schema":{"type":"object"}}))
    }
    fn execute(
        &self,
        call: CallId,
        name: String,
        input: serde_json::Value,
        cancel: CancellationToken,
    ) -> harness_runtime::actor::BoxFuture<ToolExecResult> {
        self.0.execute(call, name, input, cancel)
    }
}
fn native_actor(backend: Arc<NativeBackend>, tools: Arc<ManagedTools>) -> SessionActorHandle {
    SessionActorHandle::spawn(
        stored_config(SessionId("sess-test".into()), HarnessFeatures::default(), agy_claude_router(Tier::High)),
        backend,
        tools,
    )
    .unwrap()
}

// A controllable transport holds the first request open. No synthetic "checkpoint"
// event can be fed to the stream: the real actor must get past the tool's return.
async fn native_at_batch() -> (
    SessionActorHandle,
    Arc<NativeBackend>,
    Arc<ManagedTools>,
    tokio::sync::oneshot::Receiver<Result<harness_runtime::TurnOutcome, RuntimeError>>,
) {
    let backend = Arc::new(NativeBackend(FakeBackend::default()));
    let tools = Arc::new(ManagedTools(FakeToolRunner::new()));
    let stream_open = Arc::new(Notify::new());
    let allow_finish = Arc::new(Notify::new());
    backend.0.push_script(
        FakeStepScript::tool_calls(vec![(CallId("one-write".into()), "write".into(), json!({"path":"synthetic.txt"}))])
            .with_barriers(stream_open.clone(), allow_finish.clone()),
    );
    let actor = native_actor(backend.clone(), tools.clone());
    let open = stream_open.notified();
    tokio::pin!(open);
    open.as_mut().enable();
    let caller = actor.submit_turn_channel(TurnRequest::new("synthetic user")).await.unwrap();
    open.await;
    assert!(!actor.hot_native_parked(7).await.unwrap());
    let run = actor.hot_arm_native(7).await.unwrap().unwrap();
    assert!(
        matches!(actor.hot_snapshot(7).await, Err(RuntimeError::SessionBusy)),
        "live native request is not transferable"
    );
    allow_finish.notify_one();
    let saved = checkpoint(&actor, 7).await;
    assert!(actor.hot_native_parked(7).await.unwrap());
    assert!(saved.is_native_boundary());
    assert_eq!(saved.run_id(), &run);
    assert_eq!(saved.step_id(), &backend.0.recorded_requests()[0].step_id);
    assert_eq!(tools.0.executed_calls().len(), 1);
    assert_eq!(backend.0.recorded_requests().len(), 1);
    (actor, backend, tools, caller)
}

#[tokio::test]
async fn hot_native_boundary_same_turn_after_go_keeps_next_once_and_never_replays_write() {
    let (old, old_backend, tools, _) = native_at_batch().await;
    old.set_effort(ModelSelector {
        tier: Some(Tier::XHigh),
        explicit_model: None,
        thinking: None,
        duration: OverrideDuration::Once,
    })
    .await
    .unwrap();
    let wire = serde_json::to_vec(&checkpoint(&old, 7).await).unwrap();
    old.hot_detach(7).await.unwrap();
    old.shutdown().await.unwrap();
    let new = Arc::new(NativeBackend(FakeBackend::default()));
    new.0.push_script(FakeStepScript::text("verified on replacement"));
    let fresh = native_actor(new.clone(), tools.clone());
    let saved: ActorHandoff = serde_json::from_slice(&wire).unwrap();
    let id = saved.run_id().clone();
    let control = saved.new_input_control();
    let result = fresh.hot_attach_native(7, saved, CancellationToken::new(), control).await.unwrap();
    assert!(fresh.hot_native_parked(7).await.unwrap());
    assert!(new.0.recorded_requests().is_empty(), "standby attaches without sending");
    fresh.hot_release_with_verdict(7, Some("GO test-release".into())).await.unwrap();
    let outcome = result.await.unwrap().unwrap();
    assert_eq!(outcome.run_id, id);
    assert_eq!(outcome.steps_executed, 2);
    assert_eq!(outcome.assistant_text, "verified on replacement");
    assert_eq!(outcome.post_turn_target.tier, Tier::High);
    let requests = new.0.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].run_id, id);
    assert_eq!(requests[0].tier, Tier::XHigh);
    assert_eq!(requests[0].step_id.0, format!("{}-step-2", id.0));
    assert_eq!(requests[0].tools_schema, old_backend.0.recorded_requests()[0].tools_schema);
    let msgs = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(msgs.contains("one-write") && msgs.contains("synthetic user"));
    assert_eq!(msgs.matches("GO test-release").count(), 1);
    assert_eq!(tools.0.executed_calls().len(), 1);
    fresh.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_native_boundary_abort_releases_original_once_without_reexecuting_tool() {
    let (actor, backend, tools, caller) = native_at_batch().await;
    backend.0.push_script(FakeStepScript::text("original"));
    actor.hot_release_with_verdict(7, Some("not switched".into())).await.unwrap();
    let outcome = caller.await.unwrap().unwrap();
    assert_eq!(outcome.assistant_text, "original");
    assert_eq!(outcome.steps_executed, 2);
    let requests = backend.0.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].run_id, requests[1].run_id);
    assert_eq!(serde_json::to_string(&requests[1].messages).unwrap().matches("not switched").count(), 1);
    assert_eq!(tools.0.executed_calls().len(), 1);
    actor.shutdown().await.unwrap();
}

/// A turn on a command line client whose only step says something and then runs until it is cut.
struct ClientTurn {
    actor: SessionActorHandle,
    backend: Arc<FakeBackend>,
    cut: Arc<Notify>,
    reply: tokio::sync::oneshot::Receiver<Result<harness_runtime::TurnOutcome, RuntimeError>>,
}

fn client_actor(backend: &Arc<FakeBackend>) -> SessionActorHandle {
    let session = SessionId("client-deploys".into());
    let config = stored_config(session, HarnessFeatures::default(), agy_claude_router(Tier::Low));
    SessionActorHandle::spawn(config, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap()
}

async fn client_turn(channel: ChannelKind) -> ClientTurn {
    let (started, cut) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(channel));
    let step = FakeStepScript::from_events(vec![Ok(text("It is queued.")), Err(ProviderError::Cancelled)]);
    backend.push_script(step.with_barriers(started.clone(), cut.clone()));
    let actor = client_actor(&backend);
    let entered = started.notified();
    let reply = actor.submit_turn_channel(TurnRequest::new("deploy it")).await.unwrap();
    entered.await;
    ClientTurn { actor, backend, cut, reply }
}

fn said(backend: &FakeBackend, step: usize) -> Vec<(Role, String)> {
    let words = |blocks: &[Block]| match blocks {
        [Block::Text { text } | Block::HarnessNote { text, .. }] => text.clone(),
        other => panic!("one text, not {other:?}"),
    };
    backend.recorded_requests()[step].messages.iter().map(|m| (m.role, words(&m.blocks))).collect()
}

async fn step_has_to_end(backend: &FakeBackend) {
    let control = backend.input_controls()[0].clone();
    tokio::time::timeout(Duration::from_secs(60), control.step_has_to_end()).await.expect("the step has to end");
}

/// A command line client makes its requests by itself, so nothing of its turn can wait for a switch but the next step.
#[tokio::test]
async fn a_turn_on_a_command_line_client_that_deploys_goes_on_in_the_new_process() {
    for channel in [ChannelKind::AgyCli, ChannelKind::ClaudeInteractive] {
        let ClientTurn { actor, backend, cut, reply } = client_turn(channel).await;
        assert!(actor.hot_arm_native(7).await.unwrap().is_none(), "a switch waits for a turn that did not ask for it");
        assert!(!backend.input_controls()[0].state().step_ends);
        let run = actor.hot_arm_deployer(7).await.unwrap().expect("the deploying turn stops");
        step_has_to_end(&backend).await;
        assert_eq!(actor.hot_arm_native(7).await.unwrap(), Some(run.clone()), "the switch knows the turn");
        cut.notify_one();
        let saved = serde_json::to_vec(&checkpoint(&actor, 7).await).unwrap();
        actor.hot_detach(7).await.unwrap();
        assert!(reply.await.is_err());
        actor.shutdown().await.unwrap();

        let next = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(channel));
        next.push_script(FakeStepScript::text("It runs."));
        let actor = client_actor(&next);
        let saved: ActorHandoff = serde_json::from_slice(&saved).unwrap();
        let control = saved.new_input_control();
        let reply = actor.hot_attach_native(7, saved, CancellationToken::new(), control).await.unwrap();
        assert!(next.recorded_requests().is_empty(), "nothing goes out before the switch is done");
        actor.hot_release_with_verdict(7, Some("switched".into())).await.unwrap();
        let outcome = reply.await.unwrap().unwrap();
        assert_eq!((outcome.run_id, outcome.steps_executed), (run, 2));
        assert_eq!((outcome.status, &outcome.assistant_text[..]), (RunStatus::Succeeded, "It is queued.\nIt runs."));
        let expected = [(Role::User, "deploy it"), (Role::Assistant, "It is queued."), (Role::User, "switched")];
        assert_eq!(said(&next, 0), expected.map(|(role, text)| (role, text.to_owned())));
        assert!(!next.input_controls()[0].state().step_ends, "the next step runs as long as it likes");
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_command_line_client_hears_at_once_that_its_deployment_is_off() {
    let ClientTurn { actor, backend, cut, reply } = client_turn(ChannelKind::AgyCli).await;
    backend.push_script(FakeStepScript::text("I look why."));
    actor.hot_arm_deployer(7).await.unwrap().expect("the deploying turn stops");
    actor.hot_release_with_verdict(7, Some("not switched".into())).await.unwrap();
    step_has_to_end(&backend).await;
    cut.notify_one();
    let outcome = reply.await.unwrap().unwrap();
    assert_eq!((outcome.status, &outcome.assistant_text[..]), (RunStatus::Succeeded, "It is queued.\nI look why."));
    let expected = [(Role::User, "deploy it"), (Role::Assistant, "It is queued."), (Role::User, "not switched")];
    assert_eq!(said(&backend, 1), expected.map(|(role, text)| (role, text.to_owned())));
    assert!(!backend.input_controls()[0].state().step_ends, "the next step runs as long as it likes");
    actor.shutdown().await.unwrap();
}

/// Anthropic-compatible host (DeepSeek, etc.): not ChatGPT, so no Persistent state exists.
struct AnthropicBackend(FakeBackend);
impl harness_runtime::RuntimeBackend for AnthropicBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<ChannelKind> {
        Some(ChannelKind::Anthropic)
    }
    fn run_step(
        &self,
        r: harness_types::PreparedRequest,
        c: CancellationToken,
    ) -> harness_runtime::actor::BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(r, c)
    }
}
fn anthropic_actor(backend: Arc<AnthropicBackend>, tools: Arc<ManagedTools>) -> SessionActorHandle {
    SessionActorHandle::spawn(
        stored_config(SessionId("sess-test".into()), HarnessFeatures::default(), agy_claude_router(Tier::High)),
        backend,
        tools,
    )
    .unwrap()
}
fn signed_thinking() -> ModelEvent {
    ModelEvent::NativeItemCaptured {
        item: NativeItem {
            backend: "anthropic".into(),
            kind: "thinking".into(),
            payload: json!({"thinking":"plan the write","signature":"sig-ds-123"}),
        },
    }
}
async fn anthropic_at_batch() -> (
    SessionActorHandle,
    Arc<AnthropicBackend>,
    Arc<ManagedTools>,
    tokio::sync::oneshot::Receiver<Result<harness_runtime::TurnOutcome, RuntimeError>>,
) {
    let backend = Arc::new(AnthropicBackend(FakeBackend::default()));
    let tools = Arc::new(ManagedTools(FakeToolRunner::new()));
    let (stream_open, allow_finish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    backend.0.push_script(
        FakeStepScript::from_events(vec![
            Ok(signed_thinking()),
            Ok(ModelEvent::ToolCall {
                call_id: CallId("ds-write".into()),
                name: "write".into(),
                input: json!({"path":"synthetic.txt"}),
            }),
            Ok(ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None }),
        ])
        .with_barriers(stream_open.clone(), allow_finish.clone()),
    );
    let actor = anthropic_actor(backend.clone(), tools.clone());
    let open = stream_open.notified();
    tokio::pin!(open);
    open.as_mut().enable();
    let caller = actor.submit_turn_channel(TurnRequest::new("synthetic user")).await.unwrap();
    open.await;
    actor.hot_arm_native(9).await.unwrap().expect("non-ChatGPT API turn must arm");
    assert!(matches!(actor.hot_snapshot(9).await, Err(RuntimeError::SessionBusy)));
    allow_finish.notify_one();
    let saved = checkpoint(&actor, 9).await;
    assert!(saved.is_native_boundary() && !saved.is_hot_persistent());
    assert_eq!(tools.0.executed_calls().len(), 1);
    (actor, backend, tools, caller)
}

#[tokio::test]
async fn hot_native_anthropic_midturn_migrates_keeping_signed_thinking_and_tool_once() {
    let (old, _, tools, _) = anthropic_at_batch().await;
    let wire = serde_json::to_vec(&checkpoint(&old, 9).await).unwrap();
    old.hot_detach(9).await.unwrap();
    old.shutdown().await.unwrap();
    let new = Arc::new(AnthropicBackend(FakeBackend::default()));
    new.0.push_script(FakeStepScript::text("done on replacement"));
    let fresh = anthropic_actor(new.clone(), tools.clone());
    let saved: ActorHandoff = serde_json::from_slice(&wire).unwrap();
    let control = saved.new_input_control();
    let result = fresh.hot_attach_native(9, saved, CancellationToken::new(), control).await.unwrap();
    assert!(new.0.recorded_requests().is_empty(), "standby attaches without sending");
    fresh.hot_release_with_verdict(9, Some("GO anthropic".into())).await.unwrap();
    let outcome = result.await.unwrap().unwrap();
    assert_eq!(outcome.steps_executed, 2);
    assert_eq!(outcome.assistant_text, "done on replacement");
    let requests = new.0.recorded_requests();
    assert_eq!(requests.len(), 1);
    let msgs = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(msgs.contains("synthetic user") && msgs.contains("ds-write"));
    assert!(msgs.contains("sig-ds-123") && msgs.contains("plan the write"), "signed thinking item survives");
    assert!(msgs.contains(r#""kind":"thinking""#) && msgs.contains(r#""backend":"anthropic""#));
    assert_eq!(tools.0.executed_calls().len(), 1, "tool is never re-executed");
    fresh.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_native_anthropic_failed_migration_continues_on_old_version() {
    let (actor, backend, tools, caller) = anthropic_at_batch().await;
    backend.0.push_script(FakeStepScript::text("still old"));
    actor.hot_release_with_verdict(9, Some("migration failed".into())).await.unwrap();
    let outcome = caller.await.unwrap().unwrap();
    assert_eq!(outcome.assistant_text, "still old");
    assert_eq!(outcome.steps_executed, 2);
    let requests = backend.0.recorded_requests();
    assert_eq!(requests.len(), 2);
    let msgs = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(msgs.contains("sig-ds-123"));
    assert_eq!(msgs.matches("migration failed").count(), 1);
    assert_eq!(tools.0.executed_calls().len(), 1);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_actor_refuses_fence_after_failed_meter_write_without_interrupting_turn() {
    use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("meter-fence-fixture");
    let wid = WorkspaceId::new("meter-fence-workspace");
    let store = open_store_with_session(temp.path(), &root, &sid, &wid);
    store
        .write_with(|tx, _| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER fail_meter BEFORE INSERT ON event WHEN new.type='usage.recorded'
                          BEGIN SELECT RAISE(ABORT,'synthetic usage persistence failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    backend.push_script(FakeStepScript::from_events(vec![
        Ok(ModelEvent::PartialUsage { usage: TokenUsage { input_tokens: 3, ..Default::default() } }),
        Ok(ModelEvent::NativeItemCaptured {
            item: NativeItem {
                backend: "claude-bridge".into(),
                kind: "keeper_fence".into(),
                payload: json!({"deploy_id":1}),
            },
        }),
        Ok(ModelEvent::TextDelta { text: "old brain still serves".into() }),
        Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
    ]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root);
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), actor.submit_turn(TurnRequest::new("fixture")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.assistant_text, "old brain still serves");
    assert!(actor.hot_snapshot(1).await.unwrap().is_none());
    actor.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

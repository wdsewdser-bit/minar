use super::*;
use harness_runtime::actor::{ActorHandoff, ModelStream};
use harness_types::{ModelEvent, NativeItem, TokenUsage};
use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
};
use tokio_util::sync::CancellationToken;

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
    ModelEvent::Finished {
        finish_reason: "stop".into(),
        native_finish_reason: None,
    }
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
    tokio::time::timeout(Duration::from_secs(8), async {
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
        FakeStepScript::tool_calls(vec![(
            CallId("once".into()),
            "write".into(),
            json!({"synthetic":true}),
        )]),
        FakeStepScript::from_events(vec![
            Ok(text("before/")),
            Ok(ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 40,
                    output_tokens: 3,
                    ..Default::default()
                },
            }),
            Ok(fence(42)),
            Ok(text("must-not-read")),
            Ok(end()),
        ]),
    ]);
    let actor = spawn_actor(
        Tier::High,
        HarnessFeatures::default(),
        old_backend.clone(),
        runner.clone(),
    );
    let old_reply = actor
        .submit_turn_channel(TurnRequest::new("synthetic"))
        .await
        .unwrap();
    let state = checkpoint(&actor, 42).await;
    let run = state.run_id().clone();
    assert_eq!(state.step_id(), &old_backend.recorded_requests()[1].step_id);
    assert!(matches!(
        actor.hot_snapshot(43).await,
        Err(RuntimeError::SessionBusy)
    ));
    let bytes = serde_json::to_vec(&state).unwrap();
    actor.hot_detach(42).await.unwrap();
    assert!(old_reply.await.is_err());
    actor.shutdown().await.unwrap();

    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    let fresh = spawn_actor(
        Tier::High,
        HarnessFeatures::default(),
        backend.clone(),
        runner.clone(),
    );
    let saved: ActorHandoff = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved.backend["native_id"], "fixture-native");
    let control = saved.new_input_control();
    let rx = fresh
        .hot_attach(
            saved,
            suffix(vec![text("after"), end()]),
            CancellationToken::new(),
            control,
        )
        .await
        .unwrap();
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
        FakeStepScript::from_events(vec![
            Ok(fence(10)),
            Ok(text("one")),
            Ok(fence(11)),
            Ok(text("two")),
            Ok(end()),
        ])
        .with_barriers(started.clone(), resume.clone()),
    );
    let actor = spawn_actor(
        Tier::High,
        HarnessFeatures::default(),
        backend,
        Arc::new(FakeToolRunner::new()),
    );
    let step_started = started.notified();
    tokio::pin!(step_started);
    step_started.as_mut().enable();
    let rx = actor
        .submit_turn_channel(TurnRequest::new("fixture"))
        .await
        .unwrap();
    step_started.await;
    assert!(matches!(
        actor.hot_snapshot(10).await,
        Err(RuntimeError::SessionBusy)
    ));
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
    let _on_old_process = actor
        .submit_turn_channel(TurnRequest::new("fixture"))
        .await
        .unwrap();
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
    let fresh = spawn_actor(
        Tier::High,
        HarnessFeatures::default(),
        new.clone(),
        runner.clone(),
    );
    let input = saved.new_input_control();
    let result = fresh
        .hot_attach(
            saved,
            suffix(vec![
                ModelEvent::ToolCall {
                    call_id: CallId("read-once".into()),
                    name: "read".into(),
                    input: json!({}),
                },
                ModelEvent::Finished {
                    finish_reason: "tool_calls".into(),
                    native_finish_reason: None,
                },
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
    assert_eq!(
        new.recorded_requests().len(),
        1,
        "the resumed step uses only the old stream"
    );
    assert_eq!(new.recorded_requests()[0].tier, Tier::XHigh);
    assert_eq!(result.post_turn_target.tier, Tier::High);
    assert_eq!(runner.executed_calls().len(), 1);
    fresh.shutdown().await.unwrap();
}

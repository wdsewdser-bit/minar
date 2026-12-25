//! Inputs that arrive while a turn runs.

use std::sync::Arc;
use std::time::Duration;

use harness_runtime::{
    ContextAssemblyConfig, InputDisposition, InputPolicy, RuntimeError, SessionActorHandle, SessionActorState,
    ToolExecResult, TurnRequest,
};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::message::Block;
use harness_types::{
    BlobRef, CallId, ChannelKind, HarnessFeatures, ModelEvent, ModelSelector, OverrideDuration, ProviderError,
    RequestCapabilities, Role, SessionId, Tier,
};
use serde_json::json;
use tokio::sync::Notify;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, shared_opus_router};
use crate::support::scripted::{spawn_actor, BarrierToolRunner};
use crate::support::stored_config;

#[tokio::test]
async fn accepted_input_id_is_preserved_and_legacy_requests_still_work() {
    let backend = Arc::new(FakeBackend::default());
    backend.push_scripts([
        FakeStepScript::text("first"),
        FakeStepScript::text("second"),
        FakeStepScript::text("legacy"),
    ]);
    let actor = spawn_actor(Tier::Med, HarnessFeatures::vanilla_classic(), backend, Arc::new(FakeToolRunner::new()));
    let mut ids = Vec::new();
    for request in [
        TurnRequest::new("one").with_input_id("inp_cli_first"),
        TurnRequest::new("two").with_input_id("inp_cli_second"),
        TurnRequest::new("legacy"),
    ] {
        let outcome = actor.submit_turn(request).await.unwrap();
        assert_eq!(outcome.status, RunStatus::Succeeded);
        let input_ids = outcome
            .events
            .iter()
            .find_map(|event| match event {
                PersistentEvent::RunStarted { input_ids, .. } => Some(input_ids.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(input_ids.len(), 1);
        ids.push(input_ids[0].as_str().to_owned());
    }
    assert_eq!(&ids[..2], &["inp_cli_first", "inp_cli_second"]);
    assert!(ids[2].starts_with("input-"));
    let mut old = serde_json::to_value(TurnRequest::new("legacy serialized request")).unwrap();
    old.as_object_mut().unwrap().remove("input_id");
    assert_eq!(serde_json::from_value::<TurnRequest>(old).unwrap().input_id, None);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_turns_are_strictly_serialized() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    let turn1_started = Arc::new(Notify::new());
    let turn1_release = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("first done").with_barriers(Arc::clone(&turn1_started), Arc::clone(&turn1_release)),
        FakeStepScript::text("second done"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let a1 = actor.clone();
    let h1 = tokio::spawn(async move { a1.submit_turn(TurnRequest::new("message-1")).await });

    // The second message comes while the model works on the first.
    turn1_started.notified().await;

    let a2 = actor.clone();
    let h2 = tokio::spawn(async move { a2.submit_turn(TurnRequest::new("message-2")).await });

    // Time enough to reach the backend, if the queue let it through.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(backend.recorded_requests().len(), 1);
    let snap = actor.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Running);
    assert_eq!(snap.pending_turns, 1);

    turn1_release.notify_waiters();

    let (r1, r2) = tokio::join!(h1, h2);
    let out1 = r1.expect("join 1").expect("turn 1");
    let out2 = r2.expect("join 2").expect("turn 2");
    assert_eq!(out1.assistant_text, "first done");
    assert_eq!(out2.assistant_text, "second done");

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let text0 = format!("{:?}", reqs[0].messages[0].blocks);
    let text1 = format!("{:?}", reqs[1].messages[0].blocks);
    assert!(text0.contains("message-1"));
    assert!(text1.contains("message-2"));

    let end_snap = actor.snapshot().await.expect("end snapshot");
    assert_eq!(end_snap.state, SessionActorState::Idle);
    assert_eq!(end_snap.pending_turns, 0);
    assert_eq!(end_snap.completed_turns, 2);

    actor.shutdown().await.expect("shutdown");
}

struct DoneStream(bool);

impl futures_core::Stream for DoneStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.0 {
            std::task::Poll::Ready(None)
        } else {
            self.0 = true;
            std::task::Poll::Ready(Some(Ok(ModelEvent::Finished {
                finish_reason: "stop".to_string(),
                native_finish_reason: None,
            })))
        }
    }
}

struct DropProbeBackend {
    started: Arc<Notify>,
    release: Arc<Notify>,
    dropped_count: Arc<std::sync::atomic::AtomicUsize>,
}

struct DropGuard(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl harness_runtime::RuntimeBackend for DropProbeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities { lossless_thinking_switch: true, ..Default::default() }
    }

    fn run_step(
        &self,
        _request: harness_types::PreparedRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        std::pin::Pin<
                            Box<dyn futures_core::Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>,
                        >,
                        ProviderError,
                    >,
                > + Send
                + 'static,
        >,
    > {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let dropped = Arc::clone(&self.dropped_count);
        Box::pin(async move {
            let _guard = DropGuard(dropped);
            started.notify_waiters();
            release.notified().await;
            Ok(Box::pin(DoneStream(false))
                as std::pin::Pin<
                    Box<dyn futures_core::Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>,
                >)
        })
    }
}

#[tokio::test]
async fn steer_waits_for_unsafe_tool_but_skips_the_unopened_batch_tail() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tools =
        Arc::new(BarrierToolRunner::new(started.clone(), release.clone(), ToolExecResult::ok_readonly("kept result")));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (CallId::new("one"), "external".into(), json!({})),
            (CallId::new("two"), "external".into(), json!({})),
        ]),
        FakeStepScript::text("new run"),
    ]);
    let cfg = stored_config(SessionId::new("steer-unsafe"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("first")).await.unwrap();
    entered.await;
    let (disposition, prepare, next) = actor.admit_turn(TurnRequest::new("steer"), InputPolicy::Steer).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    assert_eq!(backend.recorded_requests().len(), 1);
    release.notify_one();
    let old =
        tokio::time::timeout(Duration::from_secs(3), old).await.expect("unopened call must not run").unwrap().unwrap();
    assert!(old
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "user_steered")));
    assert_eq!(old.tool_outputs[0].output, "kept result");
    assert!(old.tool_outputs[1].is_error);
    assert_eq!(disposition.await.unwrap(), InputDisposition::Prepare);
    prepare.send(TurnRequest::new("steer")).unwrap();
    assert_ne!(next.await.unwrap().unwrap().run_id, old.run_id);
}

/// A native tool loop (Claude SDK) only yields at a tool boundary when the run is marked waiting.
#[tokio::test]
async fn a_notice_queued_behind_a_native_run_marks_it_waiting_for_the_tool_boundary() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::ClaudeSdk));
    backend.push_scripts([
        FakeStepScript::text("long native run").with_barriers(started.clone(), release.clone()),
        FakeStepScript::text("notice handled"),
    ]);
    let cfg = stored_config(SessionId::new("native-notice"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let first = actor.submit_turn_channel(TurnRequest::new("work")).await.unwrap();
    entered.await;
    assert!(!backend.input_controls()[0].state().waiting);
    // A job notice is a plain queued turn: it has no deferred user-input channels.
    let notice = actor.submit_turn_channel(TurnRequest::new("job finished")).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    assert!(backend.input_controls()[0].state().waiting, "the bridge must stop at its next completed tool batch");
    assert!(!backend.input_controls()[0].state().steer, "a queued notice must not detach running tools");
    release.notify_one();
    first.await.unwrap().unwrap();
    notice.await.unwrap().unwrap();
}

/// While the model is only thinking or writing there is no tool boundary to wait for.
#[tokio::test]
async fn steer_interrupts_a_native_run_that_has_no_open_tool_call() {
    let (started, never_released) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::ClaudeSdk));
    backend.push_scripts([
        FakeStepScript::text("a long answer").with_barriers(started.clone(), never_released),
        FakeStepScript::text("steered run"),
    ]);
    let cfg = stored_config(SessionId::new("native-steer"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("write a lot")).await.unwrap();
    entered.await;
    let (disposition, prepare, next) =
        actor.admit_turn(TurnRequest::new("stop, do this instead"), InputPolicy::Steer).await.unwrap();
    let old = tokio::time::timeout(Duration::from_secs(3), old)
        .await
        .expect("the steer must not wait for the generation to finish")
        .unwrap()
        .unwrap();
    assert_eq!(old.status, RunStatus::Cancelled);
    assert!(old
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "user_steered")));
    assert_eq!(disposition.await.unwrap(), InputDisposition::Prepare);
    prepare.send(TurnRequest::new("stop, do this instead")).unwrap();
    assert_ne!(next.await.unwrap().unwrap().run_id, old.run_id);
}

/// An open tool call is handed to the background by the fence; cancelling the run would kill it.
#[tokio::test]
async fn steer_leaves_a_native_run_alone_while_a_tool_call_is_open() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::ClaudeSdk));
    backend.push_scripts([
        FakeStepScript::text("native run with a tool").with_barriers(started.clone(), release.clone()),
        FakeStepScript::text("steered run"),
    ]);
    let cfg =
        stored_config(SessionId::new("native-steer-tool"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("run the build")).await.unwrap();
    entered.await;
    let control = backend.input_controls()[0].clone();
    let open_call = control.open_tool_call().expect("a running native run admits its tool calls");
    let (_disposition, _prepare, _next) =
        actor.admit_turn(TurnRequest::new("also check this"), InputPolicy::Steer).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().state, SessionActorState::Running);
    assert!(control.state().steer, "the open call is detached through the fence");
    assert!(control.open_tool_call().is_none(), "no further call may start in the steered run");
    drop(open_call);
    release.notify_one();
    let old = old.await.unwrap().unwrap();
    assert_eq!(old.status, RunStatus::Succeeded, "the run was not cancelled under its open tool call");
}

#[tokio::test]
async fn steer_and_queue_work_on_next_turn_native_boundary() {
    // 1. Steer interrupts immediately when no tool call is open.
    let (started, never_released) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::AgyCli));
    backend.push_scripts([
        FakeStepScript::text("long agy turn").with_barriers(started.clone(), never_released),
        FakeStepScript::text("steered agy reply"),
    ]);
    let cfg =
        stored_config(SessionId::new("next-turn-steer"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("work")).await.unwrap();
    entered.await;
    let (disposition, prepare, next) =
        actor.admit_turn(TurnRequest::new("switch direction"), InputPolicy::Steer).await.unwrap();
    let old = tokio::time::timeout(Duration::from_secs(3), old)
        .await
        .expect("steer must interrupt NextTurn native run immediately")
        .unwrap()
        .unwrap();
    assert_eq!(old.status, RunStatus::Cancelled);
    assert!(old
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "user_steered")));
    assert_eq!(disposition.await.unwrap(), InputDisposition::Prepare);
    prepare.send(TurnRequest::new("switch direction")).unwrap();
    assert_eq!(next.await.unwrap().unwrap().assistant_text, "steered agy reply");

    // 2. Queue marks input_control waiting (without steer) so native MCP tools yield cleanly.
    let (started2, release2) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend2 = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::AgyCli));
    backend2.push_scripts([
        FakeStepScript::text("first turn").with_barriers(started2.clone(), release2.clone()),
        FakeStepScript::text("queued reply"),
    ]);
    let cfg2 =
        stored_config(SessionId::new("next-turn-queue"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor2 = SessionActorHandle::spawn(cfg2, backend2.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered2 = started2.notified();
    let first = actor2.submit_turn_channel(TurnRequest::new("first")).await.unwrap();
    entered2.await;
    let control = backend2.input_controls()[0].clone();
    assert!(!control.state().waiting);
    let (disp2, prep2, second) = actor2.admit_turn(TurnRequest::new("follow up"), InputPolicy::Queue).await.unwrap();
    assert_eq!(actor2.snapshot().await.unwrap().pending_turns, 1);
    assert!(control.state().waiting, "queued input must signal waiting on NextTurn boundary");
    assert!(!control.state().steer, "queue must not mark steer");
    assert!(!control.state().step_ends, "the input starts a turn of its own");
    tokio::time::timeout(Duration::from_secs(30), control.user_input_arrived())
        .await
        .expect("a queued message ends a wait");
    release2.notify_one();
    assert_eq!(first.await.unwrap().unwrap().status, RunStatus::Succeeded);
    assert_eq!(disp2.await.unwrap(), InputDisposition::Prepare);
    prep2.send(TurnRequest::new("follow up")).unwrap();
    assert_eq!(second.await.unwrap().unwrap().assistant_text, "queued reply");
}

/// A command line client reads an input only when it starts, and a delegated turn does not end for one.
#[tokio::test]
async fn a_delegated_turn_on_a_command_line_client_takes_an_input_with_a_new_step() {
    let [started, cut, answered] = std::array::from_fn(|_| Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::AgyCli));
    let part = ModelEvent::TextDelta { text: "looked at a".into() };
    let first = FakeStepScript::from_events(vec![Ok(part), Err(ProviderError::Cancelled)]);
    let second = FakeStepScript::text("looked at b").open_until(answered.clone());
    backend.push_scripts([first.with_barriers(started.clone(), cut.clone()), second]);
    let session = SessionId::new("delegated-input");
    let cfg = stored_config(session, HarnessFeatures::default(), agy_claude_router(Tier::Low))
        .with_context_config(ContextAssemblyConfig::new("TASK"))
        .with_in_turn_rollovers(2, None, json!({"tools":[]}));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let turn = actor.submit_turn_channel(TurnRequest::new("look at a")).await.unwrap();
    entered.await;
    let control = backend.input_controls()[0].clone();
    assert!(!control.state().step_ends);
    let (disposition, _prepare, _reply) =
        actor.admit_turn(TurnRequest::new("also look at b"), InputPolicy::Queue).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    tokio::time::timeout(Duration::from_secs(30), control.step_has_to_end()).await.expect("the step has to end");
    cut.notify_one();
    // Who sent the input hears of it while the step still runs, which can last as long as a turn.
    let told = tokio::time::timeout(Duration::from_secs(30), disposition).await.expect("the request went out");
    assert_eq!(told.unwrap(), InputDisposition::Injected);
    answered.notify_one();

    let outcome = turn.await.unwrap().unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.assistant_text, "looked at a\nlooked at b");
    let state = control.state();
    assert!(!state.waiting && !state.user_waiting && !state.step_ends, "nothing waits any more: {state:?}");
    let requests = backend.recorded_requests();
    let [_, second] = &requests[..] else { panic!("two steps of one run, not {}", requests.len()) };
    assert_eq!(second.run_id, requests[0].run_id);
    let said: Vec<_> = second.messages.iter().map(|message| (message.role, message.blocks.clone())).collect();
    let expected = [(Role::User, "look at a"), (Role::Assistant, "looked at a"), (Role::User, "also look at b")];
    assert_eq!(said, expected.map(|(role, text)| (role, vec![Block::Text { text: text.into() }])));
}

#[tokio::test]
async fn steer_cancels_an_api_step_that_is_still_generating() {
    let (started, never_released) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::text("a long answer").with_barriers(started.clone(), never_released),
        FakeStepScript::text("steered run"),
    ]);
    let cfg = stored_config(SessionId::new("api-steer"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("write a lot")).await.unwrap();
    entered.await;
    let (disposition, prepare, next) = actor.admit_turn(TurnRequest::new("stop"), InputPolicy::Steer).await.unwrap();
    let old = tokio::time::timeout(Duration::from_secs(3), old)
        .await
        .expect("the steer must not wait for the step")
        .unwrap()
        .unwrap();
    assert!(old
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "user_steered")));
    assert_eq!(disposition.await.unwrap(), InputDisposition::Prepare);
    prepare.send(TurnRequest::new("stop")).unwrap();
    assert_ne!(next.await.unwrap().unwrap().run_id, old.run_id);
}

/// A job notice cannot be injected into the next step, so the run yields once its tool batch is complete.
#[tokio::test]
async fn a_notice_queued_behind_an_api_run_follows_its_current_tool_batch() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let tools =
        Arc::new(BarrierToolRunner::new(started.clone(), release.clone(), ToolExecResult::ok_readonly("tool output")));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("a"), "read".into(), json!({}))]),
        FakeStepScript::text("notice handled"),
        FakeStepScript::text("this step of the first run must not be requested"),
    ]);
    let cfg = stored_config(SessionId::new("api-notice"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    let tool_started = started.notified();
    let first = actor.submit_turn_channel(TurnRequest::new("long task")).await.unwrap();
    tool_started.await;
    let notice = actor.submit_turn_channel(TurnRequest::new("JOB_FINISHED_NOTICE")).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    release.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(30), first)
        .await
        .expect("the run must yield after its tool batch")
        .unwrap()
        .unwrap();
    assert_eq!(first.status, RunStatus::Succeeded);
    assert!(first
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")));
    assert_eq!(first.tool_outputs[0].output, "tool output");
    let notice = notice.await.unwrap().unwrap();
    assert_ne!(notice.run_id, first.run_id);
    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 2, "the first run made no further model request");
    // This actor has no context store; the server test checks that the tool results precede the notice.
    assert!(serde_json::to_string(&requests[1].messages).unwrap().contains("JOB_FINISHED_NOTICE"));
}

/// A steer-policy notice (the quota wrap-up) is not a person waiting: a native run reaches its own boundary.
#[tokio::test]
async fn a_steering_notice_does_not_interrupt_a_generating_native_run() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::ClaudeSdk));
    backend.push_scripts([
        FakeStepScript::text("a long answer").with_barriers(started.clone(), release.clone()),
        FakeStepScript::text("wrap-up run"),
    ]);
    let cfg = stored_config(SessionId::new("native-wrap"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let old = actor.submit_turn_channel(TurnRequest::new("write a lot")).await.unwrap();
    entered.await;
    let mut notice = TurnRequest::new("quota wrap-up");
    notice.job_notification_meta = Some(json!({}));
    let (_disposition, _prepare, _next) = actor.admit_turn(notice, InputPolicy::Steer).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().state, SessionActorState::Running);
    assert!(backend.input_controls()[0].state().steer, "the run still ends at its next boundary");
    release.notify_one();
    let old = old.await.unwrap().unwrap();
    assert_eq!(old.status, RunStatus::Succeeded, "the generation was not cut off");
}

/// Cut short by a notice, the work of a run on a tier chosen for this turn only must not fall back to the baseline.
#[tokio::test]
async fn a_notice_that_follows_a_run_keeps_its_turn_scoped_tier() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let tools =
        Arc::new(BarrierToolRunner::new(started.clone(), release.clone(), ToolExecResult::ok_readonly("tool output")));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("a"), "read".into(), json!({}))]),
        FakeStepScript::text("notice handled on the same tier"),
    ]);
    let cfg =
        stored_config(SessionId::new("api-notice-tier"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    let tool_started = started.notified();
    let selector =
        ModelSelector { tier: Some(Tier::Med), explicit_model: None, thinking: None, duration: OverrideDuration::Turn };
    let first = actor.submit_turn_channel(TurnRequest::new("long task").with_override(selector)).await.unwrap();
    tool_started.await;
    let mut notice = TurnRequest::new("JOB_FINISHED_NOTICE");
    notice.job_notification_meta = Some(json!({}));
    let notice = actor.submit_turn_channel(notice).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    let waiting = backend.input_controls()[0].state();
    assert!(waiting.waiting && !waiting.user_waiting, "a notice does not end a wait");
    release.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(30), first).await.expect("first run").unwrap().unwrap();
    assert!(first
        .events
        .iter()
        .any(|e| matches!(e, PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")));
    let notice = notice.await.unwrap().unwrap();
    assert_ne!(notice.run_id, first.run_id);
    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model_id, "4h", "the first run used the tier chosen for it");
    assert_eq!(requests[1].model_id, "4h", "the notice run continues on that tier, not on the baseline");
    assert!(serde_json::to_string(&requests[1].messages).unwrap().contains("JOB_FINISHED_NOTICE"));
}

#[tokio::test]
async fn an_input_accepted_before_a_run_starts_marks_that_run_waiting() {
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (second_started, second_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()).with_channel(ChannelKind::ClaudeSdk));
    backend.push_scripts([
        FakeStepScript::text("first").with_barriers(started.clone(), release.clone()),
        FakeStepScript::text("second").with_barriers(second_started.clone(), second_release.clone()),
        FakeStepScript::text("third"),
    ]);
    let cfg = stored_config(SessionId::new("queued-early"), HarnessFeatures::default(), agy_claude_router(Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let entered = started.notified();
    let first = actor.submit_turn_channel(TurnRequest::new("one")).await.unwrap();
    entered.await;
    let (a, prepare_a, reply_a) = actor.admit_turn(TurnRequest::new("two"), InputPolicy::Queue).await.unwrap();
    let (b, prepare_b, reply_b) = actor.admit_turn(TurnRequest::new("three"), InputPolicy::Queue).await.unwrap();
    let second_entered = second_started.notified();
    release.notify_one();
    first.await.unwrap().unwrap();
    assert_eq!(a.await.unwrap(), InputDisposition::Prepare);
    prepare_a.send(TurnRequest::new("two")).unwrap();
    second_entered.await;
    // "three" was accepted while the first run was active, so nothing told the second run about it.
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1);
    let state = backend.input_controls()[1].state();
    assert!(state.waiting && state.user_waiting, "the second run must yield at its next tool boundary");
    second_release.notify_one();
    reply_a.await.unwrap().unwrap();
    assert_eq!(b.await.unwrap(), InputDisposition::Prepare);
    prepare_b.send(TurnRequest::new("three")).unwrap();
    reply_b.await.unwrap().unwrap();
}

#[tokio::test]
async fn accepted_queue_inputs_follow_the_whole_batch_in_fifo_order() {
    use harness_types::Block;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_script(FakeStepScript::tool_calls(vec![
        (CallId::new("a"), "read".into(), json!({})),
        (CallId::new("b"), "read".into(), json!({})),
    ]));
    backend.push_script(FakeStepScript::text("finished"));
    let cfg = stored_config(SessionId::new("fifo"), HarnessFeatures::default(), agy_claude_router(Tier::Low))
        .with_context_config(ContextAssemblyConfig::default());
    let tools = Arc::new(BarrierToolRunner::new(started.clone(), release.clone(), ToolExecResult::ok_readonly("ok")));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    let first_started = started.notified();
    let output = actor.submit_turn_channel(TurnRequest::new("initial")).await.unwrap();
    first_started.await;
    let (a, _, _) =
        actor.admit_turn(TurnRequest::new("queued A").with_input_id("A"), InputPolicy::Queue).await.unwrap();
    let (b, _, _) =
        actor.admit_turn(TurnRequest::new("queued B").with_input_id("B"), InputPolicy::Queue).await.unwrap();
    let second_started = started.notified();
    release.notify_one();
    second_started.await;
    assert_eq!(backend.recorded_requests().len(), 1);
    release.notify_one();
    assert_eq!(a.await.unwrap(), InputDisposition::Injected);
    assert_eq!(b.await.unwrap(), InputDisposition::Injected);
    let outcome = output.await.unwrap().unwrap();
    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].run_id, requests[1].run_id);
    let tail: Vec<_> = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|block| match block {
            Block::ToolResult { call_id, .. } => Some(call_id.as_str()),
            Block::Text { text } if text.starts_with("queued") => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tail, ["a", "b", "queued A", "queued B"]);
    assert_eq!(outcome.status, RunStatus::Succeeded);
    let state = backend.input_controls()[0].state();
    assert!(!state.waiting && !state.user_waiting, "a wait must not end for an input that is out: {state:?}");
    let actual_request = &requests[1];
    let expected = actual_request.system_layers.iter().map(|s| harness_context::estimate_tokens(s)).sum::<u64>()
        + actual_request.messages.iter().map(harness_context::estimate_message_tokens).sum::<u64>()
        + harness_context::sandwich::estimate_tool_schema_tokens(&actual_request.tools_schema);
    let ctx = actor.context_snapshot().await.unwrap();
    assert_eq!(ctx.window_usage_source, harness_runtime::WindowUsageSource::LocalEstimated);
    assert_eq!(ctx.effective_window_tokens, expected, "includes both user inputs admitted after the tool batch");
}

#[tokio::test]
async fn queue_capacity_limit_and_shutdown_or_drop_reject_pending_and_abort_inflight() {
    {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(DropProbeBackend {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            dropped_count: Arc::clone(&dropped),
        });
        let tools = Arc::new(FakeToolRunner::new());
        let cfg =
            stored_config(SessionId("sess-qfull".into()), HarnessFeatures::default(), agy_claude_router(Tier::Low))
                .with_max_pending_turns(2);
        let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

        let h1 = handle.clone();
        let t1 = tokio::spawn(async move { h1.submit_turn(TurnRequest::new("active")).await });
        started.notified().await;

        let h2 = handle.clone();
        let t2 = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("q1")).await });
        let h3 = handle.clone();
        let t3 = tokio::spawn(async move { h3.submit_turn(TurnRequest::new("q2")).await });
        while handle.snapshot().await.expect("snap").pending_turns < 2 {
            tokio::task::yield_now().await;
        }

        let overflow = handle.submit_turn(TurnRequest::new("q3")).await;
        assert_eq!(overflow, Err(RuntimeError::QueueFull { capacity: 2 }));

        handle.shutdown().await.expect("shutdown");
        assert_eq!(t1.await.expect("j1"), Err(RuntimeError::ActorClosed));
        assert_eq!(t2.await.expect("j2"), Err(RuntimeError::ActorClosed));
        assert_eq!(t3.await.expect("j3"), Err(RuntimeError::ActorClosed));
        tokio::task::yield_now().await;
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(DropProbeBackend {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            dropped_count: Arc::clone(&dropped),
        });
        let tools = Arc::new(FakeToolRunner::new());
        let cfg =
            stored_config(SessionId("sess-drop".into()), HarnessFeatures::default(), agy_claude_router(Tier::Low));
        let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

        let rx1 = handle.submit_turn_channel(TurnRequest::new("active")).await.expect("submit1");
        started.notified().await;

        let rx2 = handle.submit_turn_channel(TurnRequest::new("queued")).await.expect("submit2");
        while handle.snapshot().await.expect("snap").pending_turns < 1 {
            tokio::task::yield_now().await;
        }

        // Dropping the only handle ends the actor: it aborts the running step and refuses the queue.
        drop(handle);
        assert_eq!(rx1.await.expect("r1"), Err(RuntimeError::ActorClosed));
        assert_eq!(rx2.await.expect("r2"), Err(RuntimeError::ActorClosed));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn consecutive_queued_empty_inputs_do_not_recurse_and_run_finished_tracks_pending_ids() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    let s1 = Arc::new(Notify::new());
    let r1 = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("t1").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
        FakeStepScript::text("valid-final"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let cfg =
        stored_config(SessionId("sess-empty-drain".into()), HarnessFeatures::default(), agy_claude_router(Tier::Low))
            .with_max_pending_turns(300);
    let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let h1 = handle.clone();
    let t1 = tokio::spawn(async move { h1.submit_turn(TurnRequest::new("first")).await });
    s1.notified().await;

    let mut empty_futs = Vec::new();
    for _ in 0..200 {
        let he = handle.clone();
        empty_futs.push(tokio::spawn(async move { he.submit_turn(TurnRequest::new("   ")).await }));
    }
    while handle.snapshot().await.expect("snap").pending_turns < 200 {
        tokio::task::yield_now().await;
    }

    let hv = handle.clone();
    let tv = tokio::spawn(async move { hv.submit_turn(TurnRequest::new("valid")).await });
    while handle.snapshot().await.expect("snap").pending_turns < 201 {
        tokio::task::yield_now().await;
    }

    r1.notify_one();
    let o1 = t1.await.expect("j1").expect("o1 ok");
    let finished_pending = o1
        .events
        .iter()
        .find_map(|ev| match ev {
            PersistentEvent::RunFinished { pending_input_ids, .. } => Some(pending_input_ids.clone()),
            _ => None,
        })
        .expect("RunFinished event");
    assert_eq!(finished_pending.len(), 201);

    for f in empty_futs {
        assert_eq!(f.await.expect("je"), Err(RuntimeError::EmptyTurnInput));
    }
    let ov = tv.await.expect("jv").expect("valid turn ok");
    assert_eq!(ov.assistant_text, "valid-final");
}

#[tokio::test]
async fn shutdown_awaits_aborted_tasks_closes_queue_and_rejects_remaining_commands() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = Arc::new(DropProbeBackend {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        dropped_count: Arc::clone(&dropped),
    });
    let cfg = stored_config(
        SessionId("sess-shutdown-drain".into()),
        HarnessFeatures::default(),
        agy_claude_router(Tier::Low),
    );
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn");

    let rx1 = handle.submit_turn_channel(TurnRequest::new("active")).await.expect("s1");
    started.notified().await;

    let rx2 = handle.submit_turn_channel(TurnRequest::new("queued")).await.expect("s2");
    while handle.snapshot().await.expect("snap").pending_turns < 1 {
        tokio::task::yield_now().await;
    }

    // When shutdown returns, the running step has ended and the queue is empty.
    handle.shutdown().await.expect("shutdown ok");
    assert_eq!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "in-flight background task must already be terminated before shutdown returns"
    );
    assert_eq!(rx1.await.expect("r1"), Err(RuntimeError::ActorClosed));
    assert_eq!(rx2.await.expect("r2"), Err(RuntimeError::ActorClosed));
    assert_eq!(handle.submit_turn(TurnRequest::new("after shutdown")).await, Err(RuntimeError::ActorClosed));
}

#[tokio::test]
async fn can_join_next_step_ends_run_for_image_or_oversized_queued_input() {
    for (case_name, make_req) in [
        (
            "image_attachment",
            Box::new(|| {
                let mut req = TurnRequest::new("look at this image");
                req.user_content = vec![
                    Block::Text { text: "look at this image".into() },
                    Block::Image {
                        blob: BlobRef::from_bytes(b"img-bytes", "image/png"),
                        alt_text: Some("shot".into()),
                    },
                ];
                req
            }) as Box<dyn Fn() -> TurnRequest>,
        ),
        ("exceeds_byte_budget", Box::new(|| TurnRequest::new("x".repeat(20 * 1024)))),
    ] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId::new("c1"), "bash".into(), json!({}))]),
            FakeStepScript::text("second run handled queued input"),
        ]);
        let tools = Arc::new(BarrierToolRunner::new(
            started.clone(),
            release.clone(),
            ToolExecResult::ok_readonly("tool done"),
        ));
        let cfg = stored_config(
            SessionId::new(format!("join-{case_name}")),
            HarnessFeatures::default(),
            shared_opus_router(&format!("join-{case_name}"), Tier::Low),
        )
        .with_context_config(ContextAssemblyConfig::default());
        let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

        let hit = started.notified();
        let run1 = actor.submit_turn_channel(TurnRequest::new("first run")).await.unwrap();
        hit.await;

        let (disp, _tx, run2) = actor.admit_turn(make_req().with_input_id("q1"), InputPolicy::Queue).await.unwrap();
        release.notify_one();

        let out1 = run1.await.unwrap().unwrap();
        assert_eq!(out1.status, RunStatus::Succeeded, "case={case_name}");
        assert_eq!(
            disp.await.unwrap(),
            InputDisposition::Prepare,
            "case={case_name} must NOT inline-join the current run"
        );
        let _ = _tx.send(make_req().with_input_id("q1"));
        let out2 = run2.await.unwrap().unwrap();
        assert_eq!(out2.assistant_text, "second run handled queued input");
        assert_ne!(out1.run_id, out2.run_id, "case={case_name} must run in its own run");
        actor.shutdown().await.unwrap();
    }
}

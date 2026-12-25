//! Keeping the prompt cache of an idle session alive.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::cache_keepalive::{Policy, Probe, SavedKeeper, Settings};
use harness_runtime::{
    ActorRevertRequest, Clock, ContextAssemblyConfig, ContextRevertMode, ManualClock, RevertTarget, RuntimeBackend,
    SessionActorHandle, SystemClock, ToolExecResult, TurnRequest,
};
use harness_types::events::RunStatus;
use harness_types::rpc::RevertMode;
use harness_types::{
    CallId, ChannelKind, HarnessFeatures, ModelEvent, ModelSelector, OverrideDuration, PreparedRequest, ProviderError,
    RequestCapabilities, SessionId, Tier, TokenUsage,
};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, shared_opus_router};
use crate::support::scripted::BarrierToolRunner;
use crate::support::stored_config;

struct Mock {
    fake: FakeBackend,
    probes: Arc<AtomicUsize>,
    gate: Arc<Notify>,
    started: Arc<Notify>,
    hold: Arc<AtomicBool>,
    limit: u32,
    persisted: Arc<Mutex<Option<(PreparedRequest, String)>>>,
    status: Mutex<Value>,
    status_updates: AtomicUsize,
    probe_errors: Arc<Mutex<VecDeque<ProviderError>>>,
}
impl Mock {
    fn new(limit: u32) -> Self {
        Self {
            fake: FakeBackend::default(),
            probes: Arc::new(AtomicUsize::new(0)),
            gate: Arc::new(Notify::new()),
            started: Arc::new(Notify::new()),
            hold: Arc::new(AtomicBool::new(false)),
            limit,
            persisted: Default::default(),
            status: Default::default(),
            status_updates: AtomicUsize::new(0),
            probe_errors: Default::default(),
        }
    }
}
impl RuntimeBackend for Mock {
    fn capabilities(&self) -> RequestCapabilities {
        self.fake.capabilities()
    }
    fn run_step(&self, r: PreparedRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
    fn cache_keepalive_policy(&self, _: &PreparedRequest) -> Option<Policy> {
        let mut s = Settings::default();
        s.max_idle_keepalives = self.limit;
        Some(s.resolve("mock", "m", ChannelKind::Anthropic, None))
    }
    fn cache_keepalive_restore(&self, _: &SessionId) -> Option<(PreparedRequest, SavedKeeper)> {
        let (request, json) = self.persisted.lock().unwrap().clone()?;
        Some((request, serde_json::from_str(&json).unwrap()))
    }
    fn cache_keepalive_save(&self, request: &PreparedRequest, saved: SavedKeeper, _: bool) {
        *self.persisted.lock().unwrap() = Some((request.clone(), serde_json::to_string(&saved).unwrap()));
    }
    fn cache_keepalive_invalidate(&self, _: &SessionId) {
        self.persisted.lock().unwrap().take();
    }
    fn cache_keepalive_status(&self, _: &SessionId, status: Value) {
        *self.status.lock().unwrap() = status;
        self.status_updates.fetch_add(1, Ordering::SeqCst);
    }
    fn cache_keepalive(&self, _: PreparedRequest, _: CancellationToken) -> BoxFuture<Result<Probe, ProviderError>> {
        let n = self.probes.clone();
        let g = self.gate.clone();
        let started = self.started.clone();
        let hold = self.hold.clone();
        let probe_errors = self.probe_errors.clone();
        Box::pin(async move {
            n.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            if hold.load(Ordering::SeqCst) {
                g.notified().await;
            }
            if let Some(error) = probe_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(Probe { hit: Some(true), ..Default::default() })
        })
    }
}
fn spawn(b: Arc<Mock>) -> SessionActorHandle {
    spawn_with_clock(b, Arc::new(SystemClock))
}
fn spawn_with_clock(b: Arc<Mock>, clock: Arc<dyn Clock>) -> SessionActorHandle {
    SessionActorHandle::spawn(
        stored_config(SessionId::new("cache-test"), HarnessFeatures::ultra_saver(), agy_claude_router(Tier::Low))
            .with_clock(clock),
        b,
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap()
}
async fn advance(a: &SessionActorHandle, secs: u64) {
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::task::yield_now().await;
    a.snapshot().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn cache_keepalive_saved_actor_ticks_after_restart_but_not_after_expiry() {
    let clock = Arc::new(ManualClock::new(100_000));
    let first = Arc::new(Mock::new(3));
    first.fake.push_scripts([FakeStepScript::text_with_cache_read("OK", 8000)]);
    let actor = spawn_with_clock(first.clone(), clock.clone());
    actor.submit_turn(TurnRequest::new("real")).await.unwrap();
    assert!(first.persisted.lock().unwrap().as_ref().unwrap().1.contains("started_ms"));
    actor.shutdown().await.unwrap();

    clock.advance_ms(244_000);
    let second = Arc::new(Mock { persisted: first.persisted.clone(), ..Mock::new(3) });
    let actor = spawn_with_clock(second.clone(), clock.clone());
    assert_eq!(second.status.lock().unwrap()["next_at_ms"], 345_000);
    assert_eq!(second.probes.load(Ordering::SeqCst), 0);
    tokio::task::yield_now().await;
    clock.advance_ms(1_000);
    second.started.notified().await;
    actor.snapshot().await.unwrap();
    assert_eq!(second.probes.load(Ordering::SeqCst), 1);
    assert_eq!(second.status.lock().unwrap()["count"], 1);
    actor.shutdown().await.unwrap();

    clock.advance_ms(300_000);
    let third = Arc::new(Mock { persisted: first.persisted.clone(), ..Mock::new(3) });
    let actor = spawn_with_clock(third.clone(), clock.clone());
    assert_eq!(third.status.lock().unwrap()["reason"], "ttl_expired");
    assert_eq!(third.status.lock().unwrap()["count"], 1);
    assert!(third.status.lock().unwrap()["next_at_ms"].is_null());
    tokio::task::yield_now().await;
    clock.advance_ms(10_000);
    actor.snapshot().await.unwrap();
    assert_eq!(third.probes.load(Ordering::SeqCst), 0);
    actor.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cache_keepalive_429_retries_on_actor_path_only_after_cooldown() {
    let clock = Arc::new(ManualClock::new(100_000));
    let b = Arc::new(Mock::new(4));
    *b.probe_errors.lock().unwrap() = VecDeque::from([
        ProviderError::RateLimited { message: "HTTP 429".into(), retry_after_ms: None },
        ProviderError::Transport { message: "connection closed".into(), retryable: true },
    ]);
    b.fake.push_scripts([FakeStepScript::text_with_cache_read("warm", 8000)]);
    let actor = spawn_with_clock(b.clone(), clock.clone());
    actor.submit_turn(TurnRequest::new("real")).await.unwrap();
    tokio::task::yield_now().await;
    clock.advance_ms(245_000);
    b.started.notified().await;
    actor.snapshot().await.unwrap();
    // A confirmed 429 starts backoff without spending an idle keepalive slot.
    assert_eq!(b.status.lock().unwrap()["count"], 0);
    assert_eq!(b.status.lock().unwrap()["failures"], 1);
    assert_eq!(b.status.lock().unwrap()["next_at_ms"], 375_000);
    assert_eq!(b.status.lock().unwrap()["expires_at_ms"], 400_000);

    for _ in 0..5 {
        clock.advance_ms(5_000);
        tokio::task::yield_now().await;
        actor.snapshot().await.unwrap();
        assert_eq!(b.probes.load(Ordering::SeqCst), 1, "no repeated dials at 5s");
    }
    clock.advance_ms(5_000);
    b.started.notified().await;
    actor.snapshot().await.unwrap();
    assert_eq!(b.probes.load(Ordering::SeqCst), 2);
    // An ambiguous transport error consumes a slot and retains the 5-second retry floor.
    assert_eq!(b.status.lock().unwrap()["count"], 1);
    assert_eq!(b.status.lock().unwrap()["failures"], 2);
    clock.advance_ms(4_000);
    tokio::task::yield_now().await;
    actor.snapshot().await.unwrap();
    assert_eq!(b.probes.load(Ordering::SeqCst), 2);
    clock.advance_ms(1_000);
    b.started.notified().await;
    actor.snapshot().await.unwrap();
    assert_eq!(b.probes.load(Ordering::SeqCst), 3);
    assert_eq!(b.status.lock().unwrap()["count"], 2);
    assert_eq!(b.status.lock().unwrap()["failures"], 0);
    assert_eq!(b.status.lock().unwrap()["expires_at_ms"], 680_000);
    actor.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cache_keepalive_cooldown_does_not_block_foreground_turn() {
    let clock = Arc::new(ManualClock::new(100_000));
    let b = Arc::new(Mock::new(3));
    b.probe_errors
        .lock()
        .unwrap()
        .push_back(ProviderError::RateLimited { message: "HTTP 429".into(), retry_after_ms: Some(600_000) });
    b.fake.push_scripts([
        FakeStepScript::text_with_cache_read("initial", 8000),
        FakeStepScript::text_with_cache_read("resumed", 8000),
    ]);
    let actor = spawn_with_clock(b.clone(), clock.clone());
    actor.submit_turn(TurnRequest::new("real")).await.unwrap();
    tokio::task::yield_now().await;
    clock.advance_ms(245_000);
    b.started.notified().await;
    actor.snapshot().await.unwrap();
    assert!(b.status.lock().unwrap()["next_at_ms"].is_null());
    // Foreground resumption is ordinary work, not an idle keeper probe.
    actor.submit_turn(TurnRequest::new("quota resumed")).await.unwrap();
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    assert_eq!(b.status.lock().unwrap()["expires_at_ms"], 645_000);
    assert_eq!(b.status.lock().unwrap()["failures"], 0);
    actor.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn probes_wait_for_the_threshold_keep_to_the_limit_and_stop_after_a_model_change() {
    let b = Arc::new(Mock::new(1));
    b.fake.push_scripts((0..3).map(|_| FakeStepScript::text_with_cache_read("OK", 8000)));
    let a = spawn(b.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    advance(&a, 244).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 0);
    advance(&a, 1).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    a.submit_turn(TurnRequest::new("real again")).await.unwrap();
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 2);
    a.update_baseline(pinned(Tier::High)).await.unwrap();
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 2);
    a.shutdown().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn no_probe_during_turn_or_after_ttl() {
    let b = Arc::new(Mock::new(3));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    b.fake
        .push_script(FakeStepScript::text_with_cache_read("OK", 8000).with_barriers(entered.clone(), release.clone()));
    let a = spawn(b.clone());
    let done = a.submit_turn_channel(TurnRequest::new("running")).await.unwrap();
    entered.notified().await;
    advance(&a, 301).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 0);
    release.notify_one();
    done.await.unwrap().unwrap();
    advance(&a, 1).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 0);
    a.shutdown().await.unwrap();
}
#[tokio::test]
async fn real_request_cancels_probe_instead_of_waiting() {
    let b = Arc::new(Mock::new(3));
    b.hold.store(true, Ordering::SeqCst);
    b.fake.push_scripts((0..2).map(|_| FakeStepScript::text_with_cache_read("OK", 8000)));
    let clock = Arc::new(ManualClock::new(1_000));
    let a = spawn_with_clock(b.clone(), clock.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    // The actor can still be completing the turn when the caller gets its result.
    // Poll the actor to the next idle select before moving its one-second timer.
    a.snapshot().await.unwrap();
    clock.advance_ms(245_000);
    tokio::time::timeout(Duration::from_secs(30), b.started.notified()).await.unwrap();
    // The probe is held open on purpose; a user turn must not queue behind it.
    let outcome = tokio::time::timeout(Duration::from_secs(5), a.submit_turn(TurnRequest::new("queued")))
        .await
        .expect("user turn must not wait for the cache probe")
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(b.fake.recorded_requests().len(), 2);
    let snapshot = tokio::time::timeout(Duration::from_secs(30), a.snapshot()).await.unwrap().unwrap();
    assert_eq!(snapshot.pending_turns, 0);
    a.shutdown().await.unwrap();
}
#[tokio::test]
async fn snapshot_and_control_remain_responsive_during_cache_probe() {
    let b = Arc::new(Mock::new(3));
    b.hold.store(true, Ordering::SeqCst);
    b.fake.push_scripts([FakeStepScript::text_with_cache_read("OK", 8000)]);
    let clock = Arc::new(ManualClock::new(1_000));
    let a = spawn_with_clock(b.clone(), clock.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    a.snapshot().await.unwrap();
    clock.advance_ms(245_000);
    let deadline = Duration::from_secs(3);
    tokio::time::timeout(deadline, b.started.notified()).await.unwrap();
    let snapshot = tokio::time::timeout(deadline, a.snapshot()).await.unwrap().unwrap();
    assert_eq!(snapshot.completed_turns, 1);
    assert!(!tokio::time::timeout(deadline, a.cancel_active_turn()).await.unwrap().unwrap());
    tokio::time::timeout(deadline, a.update_baseline(pinned(Tier::High))).await.unwrap().unwrap();
    assert_eq!(b.status.lock().unwrap()["reason"], "configuration_changed");
    b.gate.notify_one();
    // Completion is polled before a snapshot when both are ready. An invalidated
    // probe cannot restore the old cache baseline even though it reports a hit.
    a.snapshot().await.unwrap();
    assert!(b.persisted.lock().unwrap().is_none());
    assert_eq!(b.status.lock().unwrap()["count"], 0);
    a.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn settings_changed_before_the_first_turn_still_build_a_baseline() {
    let b = Arc::new(Mock::new(1));
    b.fake.push_script(FakeStepScript::text_with_cache_read("OK", 0));
    let a = spawn(b.clone());
    a.update_baseline(pinned(Tier::High)).await.unwrap();
    a.submit_turn(TurnRequest::new("first")).await.unwrap();
    a.snapshot().await.unwrap();
    assert_ne!(b.status.lock().unwrap()["reason"], "configuration_changed");
    a.shutdown().await.unwrap();
}
fn pinned(tier: Tier) -> ModelSelector {
    ModelSelector { tier: Some(tier), explicit_model: None, thinking: None, duration: OverrideDuration::Pinned }
}

#[tokio::test(start_paused = true)]
async fn settings_that_leave_the_model_alone_keep_the_prefix_warm() {
    let b = Arc::new(Mock::new(3));
    b.fake.push_script(FakeStepScript::text_with_cache_read("OK", 8000));
    let a = spawn(b.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();

    // The session runs on Low. Every open session gets these commands when any tier or provider is edited.
    let mut config = agy_claude_router(Tier::Low);
    config.tier_bindings[2].primary.model_id = "fable".into();
    a.refresh_tier_bindings(config.tier_bindings, config.enabled_pool).await.unwrap();
    a.update_baseline(pinned(Tier::Low)).await.unwrap();
    let unknown = ModelSelector { explicit_model: Some("claude/none".into()), ..pinned(Tier::High) };
    a.set_effort(unknown).await.expect_err("an unknown model is rejected");

    assert!(b.persisted.lock().unwrap().is_some(), "the saved baseline must survive");
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    a.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_setting_that_moves_the_session_to_another_model_drops_the_warm_prefix() {
    for change in ["tier binding", "baseline", "override"] {
        let b = Arc::new(Mock::new(3));
        b.fake.push_script(FakeStepScript::text_with_cache_read("OK", 8000));
        let a = spawn(b.clone());
        a.submit_turn(TurnRequest::new("real")).await.unwrap();
        match change {
            "tier binding" => {
                let mut config = agy_claude_router(Tier::Low);
                config.tier_bindings[0].primary.model_id = "4h".into();
                a.refresh_tier_bindings(config.tier_bindings, config.enabled_pool).await.unwrap();
            }
            "baseline" => drop(a.update_baseline(pinned(Tier::High)).await.unwrap()),
            _ => drop(a.set_effort(pinned(Tier::High)).await.unwrap()),
        }
        assert_eq!(b.status.lock().unwrap()["reason"], "configuration_changed", "{change}");
        assert!(b.persisted.lock().unwrap().is_none(), "{change}");
        advance(&a, 245).await;
        assert_eq!(b.probes.load(Ordering::SeqCst), 0, "{change}");
        a.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn zero_never_sends() {
    let b = Arc::new(Mock::new(0));
    b.fake.push_script(FakeStepScript::text_with_cache_read("OK", 8000));
    let a = spawn(b.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 0);
    a.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cache_idle_coalesces_early_checks_without_moving_probe_or_expiry() {
    let clock = Arc::new(ManualClock::new(100_000));
    let b = Arc::new(Mock::new(3));
    b.fake.push_scripts([FakeStepScript::text_with_cache_read("ok", 8000)]);
    let actor = spawn_with_clock(b.clone(), clock.clone());
    actor.submit_turn(TurnRequest::new("real")).await.unwrap();
    tokio::task::yield_now().await;
    let before = b.status_updates.load(Ordering::SeqCst);
    for _ in 0..244 {
        clock.advance_ms(1_000);
        tokio::task::yield_now().await;
        actor.snapshot().await.unwrap();
    }
    assert_eq!(b.probes.load(Ordering::SeqCst), 0);
    let refreshes = b.status_updates.load(Ordering::SeqCst) - before;
    assert!((1..=17).contains(&refreshes), "unexpected refreshes: {refreshes}");
    clock.advance_ms(1_000);
    b.started.notified().await;
    actor.snapshot().await.unwrap();
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    clock.advance_ms(300_000);
    tokio::task::yield_now().await;
    actor.snapshot().await.unwrap();
    assert_eq!(b.status.lock().unwrap()["reason"], "ttl_expired");
    let expired = b.status_updates.load(Ordering::SeqCst);
    for _ in 0..4 {
        clock.advance_ms(60_000);
        tokio::task::yield_now().await;
        actor.snapshot().await.unwrap();
    }
    assert_eq!(b.status_updates.load(Ordering::SeqCst), expired);
    assert_eq!(b.probes.load(Ordering::SeqCst), 1);
    actor.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn active_turn_after_expiry_never_reports_expired_and_refreshes_on_step_usage() {
    let clock = Arc::new(ManualClock::new(100_000));
    let b = Arc::new(Mock::new(3));
    let step1_entered = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let tool_entered = Arc::new(Notify::new());
    let tool_release = Arc::new(Notify::new());
    let step2_entered = Arc::new(Notify::new());
    let step2_release = Arc::new(Notify::new());

    // Turn 1 at t=100_000ms (300s TTL -> expires at 400_000ms).
    b.fake.push_scripts([
        FakeStepScript::text_with_cache_read("turn 1", 80_000),
        // Turn 2 step 1: blocks before usage, then emits Usage (94% cache read) + ToolCall.
        FakeStepScript::from_events(vec![
            Ok(ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 100_000,
                    output_tokens: 200,
                    cache_read_tokens: 94_000,
                    cache_write_tokens: 0,
                    ..TokenUsage::default()
                },
            }),
            Ok(ModelEvent::ToolCall {
                call_id: CallId::new("c1"),
                name: "slow_tool".into(),
                input: serde_json::json!({}),
            }),
            Ok(ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None }),
        ])
        .with_barriers(step1_entered.clone(), step1_release.clone()),
        // Turn 2 step 2: runs after tool completes.
        FakeStepScript::text_with_cache_read("turn 2 done", 96_000)
            .with_barriers(step2_entered.clone(), step2_release.clone()),
    ]);

    let tools = Arc::new(BarrierToolRunner::new(
        tool_entered.clone(),
        tool_release.clone(),
        ToolExecResult::ok_readonly("tool done"),
    ));
    let actor = SessionActorHandle::spawn(
        stored_config(
            SessionId::new("cache-active-fresh"),
            HarnessFeatures::ultra_saver(),
            agy_claude_router(Tier::Low),
        )
        .with_clock(clock.clone()),
        b.clone(),
        tools,
    )
    .unwrap();

    // Complete turn 1 and let cache expire past 300s TTL (at t=500_000ms).
    actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    clock.advance_ms(400_000);
    tokio::task::yield_now().await;
    actor.snapshot().await.unwrap();
    {
        let st = b.status.lock().unwrap().clone();
        assert_eq!(st["cache_status"], "expired");
        assert_eq!(st["remaining_ms"], 0);
        assert_eq!(st["turn_running"], false);
    }

    // Start turn 2 at t=500_000ms. Before step 1 emits usage, status MUST NOT report expired!
    let done = actor.submit_turn_channel(TurnRequest::new("turn 2")).await.unwrap();
    step1_entered.notified().await;
    actor.snapshot().await.unwrap();
    {
        let st = b.status.lock().unwrap().clone();
        assert_eq!(st["turn_running"], true);
        assert_eq!(st["cache_status"], "active_turn");
        assert_eq!(st["reason"], "turn_running");
        assert!(
            st["expires_at_ms"].is_null(),
            "stale expired pre-turn expires_at_ms must be suppressed during active turn: {st}"
        );
        assert!(st["remaining_ms"].is_null(), "stale expired remaining_ms must be suppressed during active turn: {st}");
    }

    // Release step 1 so it emits Usage + enters RunningTools.
    step1_release.notify_one();
    tool_entered.notified().await;
    actor.snapshot().await.unwrap();
    {
        let st = b.status.lock().unwrap().clone();
        assert_eq!(st["turn_running"], true);
        assert_eq!(st["cache_status"], "active_turn");
        assert_eq!(st["last_activity_ms"], 500_000);
        assert_eq!(st["ttl_ms"], 300_000);
        assert_eq!(st["expires_at_ms"], 800_000);
        assert_eq!(st["remaining_ms"], 300_000);
    }

    // Tool runs for 60s, then step 2 starts at t=560_000ms and completes at t=560_000ms.
    clock.advance_ms(60_000);
    tool_release.notify_one();
    step2_entered.notified().await;
    step2_release.notify_one();
    done.await.unwrap().unwrap();
    actor.snapshot().await.unwrap();
    {
        let st = b.status.lock().unwrap().clone();
        assert_eq!(st["turn_running"], false);
        assert_eq!(st["cache_status"], "warm");
        assert_eq!(st["last_activity_ms"], 560_000);
        assert_eq!(st["expires_at_ms"], 860_000);
        assert_eq!(st["remaining_ms"], 300_000);
    }
    actor.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn request_cache_usage_refreshes_last_activity_mid_turn_without_aggregate_overwrite() {
    let clock = Arc::new(ManualClock::new(100_000));
    let b = Arc::new(Mock::new(3));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    // Step starts at t=100_000, advances clock to 140_000 before RequestCacheUsage is emitted.
    b.fake.push_script(
        FakeStepScript::from_events(vec![
            Ok(ModelEvent::RequestCacheUsage { cache_read_tokens: 88_000, cache_write_tokens: 500 }),
            Ok(ModelEvent::TextDelta { text: "bridge reply".into() }),
            Ok(ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 180_000,
                    output_tokens: 300,
                    cache_read_tokens: 170_000,
                    cache_write_tokens: 1_000,
                    ..TokenUsage::default()
                },
            }),
            Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
        ])
        .with_barriers(entered.clone(), release.clone()),
    );

    let actor = spawn_with_clock(b.clone(), clock.clone());
    let done = actor.submit_turn_channel(TurnRequest::new("bridge turn")).await.unwrap();
    entered.notified().await;
    clock.advance_ms(40_000);
    release.notify_one();
    done.await.unwrap().unwrap();
    actor.snapshot().await.unwrap();

    let st = b.status.lock().unwrap().clone();
    assert_eq!(st["turn_running"], false);
    assert_eq!(st["cache_status"], "warm");
    assert_eq!(
        st["last_activity_ms"], 140_000,
        "RequestCacheUsage timestamp must update last_activity_ms without being overwritten by step start (100_000): {st}"
    );
    assert_eq!(st["expires_at_ms"], 440_000);
    assert_eq!(st["remaining_ms"], 300_000);
    actor.shutdown().await.unwrap();
}

struct KeepaliveMock {
    fake: FakeBackend,
    probes: Arc<AtomicUsize>,
    status_updates: Arc<AtomicUsize>,
    persisted: Arc<Mutex<Option<(PreparedRequest, SavedKeeper)>>>,
    status: Arc<Mutex<Value>>,
    max_idle: u32,
    enabled: bool,
    min_prefix: u64,
}

impl KeepaliveMock {
    fn new(max_idle: u32, enabled: bool, min_prefix: u64) -> Self {
        Self {
            fake: FakeBackend::default(),
            probes: Arc::new(AtomicUsize::new(0)),
            status_updates: Arc::new(AtomicUsize::new(0)),
            persisted: Default::default(),
            status: Default::default(),
            max_idle,
            enabled,
            min_prefix,
        }
    }
}

impl RuntimeBackend for KeepaliveMock {
    fn capabilities(&self) -> RequestCapabilities {
        self.fake.capabilities()
    }
    fn run_step(&self, r: PreparedRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
    fn cache_keepalive_policy(&self, _: &PreparedRequest) -> Option<Policy> {
        let mut s = Settings::default();
        s.enabled = self.enabled;
        s.max_idle_keepalives = self.max_idle;
        s.min_prefix_tokens = self.min_prefix;
        Some(s.resolve("mock", "m", ChannelKind::Anthropic, None))
    }
    fn cache_keepalive_restore(&self, _: &SessionId) -> Option<(PreparedRequest, SavedKeeper)> {
        self.persisted.lock().unwrap().clone()
    }
    fn cache_keepalive_save(&self, request: &PreparedRequest, saved: SavedKeeper, _: bool) {
        *self.persisted.lock().unwrap() = Some((request.clone(), saved));
    }
    fn cache_keepalive_invalidate(&self, _: &SessionId) {
        self.persisted.lock().unwrap().take();
    }
    fn cache_keepalive_status(&self, _: &SessionId, status: Value) {
        *self.status.lock().unwrap() = status;
        self.status_updates.fetch_add(1, Ordering::SeqCst);
    }
    fn cache_keepalive(&self, _: PreparedRequest, _: CancellationToken) -> BoxFuture<Result<Probe, ProviderError>> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Probe { hit: Some(true), ..Default::default() }) })
    }
}

#[tokio::test(start_paused = true)]
async fn idle_cache_deadline_does_not_spin_after_terminal_reasons() {
    for (label, max_idle, enabled, min_prefix, cache_read) in [
        ("idle_limit_zero", 0, true, 1000, 8000),
        ("disabled", 3, false, 1000, 8000),
        ("prefix_too_small", 3, true, 50_000, 8000),
    ] {
        let clock = Arc::new(ManualClock::new(100_000));
        let backend = Arc::new(KeepaliveMock::new(max_idle, enabled, min_prefix));
        backend.fake.push_scripts([FakeStepScript::text_with_cache_read("ok", cache_read)]);
        let actor = SessionActorHandle::spawn(
            stored_config(
                SessionId::new(format!("spin-{label}")),
                HarnessFeatures::ultra_saver(),
                shared_opus_router(&format!("spin-{label}"), Tier::Low),
            )
            .with_clock(clock.clone()),
            backend.clone(),
            Arc::new(FakeToolRunner::new()),
        )
        .unwrap();

        actor.submit_turn(TurnRequest::new("warm")).await.unwrap();
        actor.snapshot().await.unwrap();
        let before = backend.status_updates.load(Ordering::SeqCst);

        // Advance well past normal 1s/15s cadence across 300s: must produce ZERO wakeups/spins!
        for _ in 0..30 {
            clock.advance_ms(10_000);
            tokio::task::yield_now().await;
        }
        actor.snapshot().await.unwrap();
        assert_eq!(
            backend.status_updates.load(Ordering::SeqCst),
            before,
            "idle_cache_deadline spun during terminal stop reason '{label}'"
        );
        assert_eq!(backend.probes.load(Ordering::SeqCst), 0);
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn failed_provider_step_preserves_existing_live_cache_baseline() {
    let clock = Arc::new(ManualClock::new(100_000));
    let backend = Arc::new(KeepaliveMock::new(3, true, 1000));
    backend.fake.push_scripts([
        FakeStepScript::text_with_cache_read("warmed", 8000),
        FakeStepScript::from_events(vec![Err(ProviderError::RateLimited {
            message: "HTTP 429".into(),
            retry_after_ms: Some(5_000),
        })]),
    ]);
    let actor = SessionActorHandle::spawn(
        stored_config(
            SessionId::new("preserve-429"),
            HarnessFeatures::ultra_saver(),
            shared_opus_router("preserve-429", Tier::Low),
        )
        .with_clock(clock.clone()),
        backend.clone(),
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap();

    let t1 = actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    assert_eq!(t1.status, RunStatus::Succeeded);
    assert!(backend.persisted.lock().unwrap().is_some(), "turn 1 should establish persisted cache baseline");

    // Turn 2 fails with 429: MUST NOT wipe persisted cache or live cache_keeper.started!
    let t2 = actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
    assert_eq!(t2.status, RunStatus::Failed);
    assert!(backend.persisted.lock().unwrap().is_some(), "429 failure must NOT destroy live persisted cache baseline");
    // Advance clock to keepalive threshold: live baseline from Turn 1 still triggers a probe!
    actor.snapshot().await.unwrap();
    clock.advance_ms(245_000);
    tokio::task::yield_now().await;
    actor.snapshot().await.unwrap();
    assert_eq!(
        backend.probes.load(Ordering::SeqCst),
        1,
        "live 1h cache baseline must survive a failed 429 turn and still keepalive"
    );
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_context_revert_stops_the_cache_keeper_and_shows_it_at_once() {
    let clock = Arc::new(ManualClock::new(100_000));
    let backend = Arc::new(KeepaliveMock::new(3, true, 1000));
    backend.fake.push_scripts([
        FakeStepScript::text_with_cache_read("r1", 8000),
        FakeStepScript::text_with_cache_read("r2", 8000),
    ]);
    let cfg = stored_config(
        SessionId::new("mem-revert-cache"),
        HarnessFeatures::ultra_saver(),
        shared_opus_router("mem-revert-cache", Tier::Low),
    )
    .with_clock(clock.clone())
    .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();

    actor.submit_turn(TurnRequest::new("first")).await.unwrap();
    actor.submit_turn(TurnRequest::new("second")).await.unwrap();
    assert!(backend.persisted.lock().unwrap().is_some());

    let after_first_turn = actor.context_snapshot().await.unwrap().checkpoints[0].checkpoint_id.clone();
    actor
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(after_first_turn),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert!(backend.persisted.lock().unwrap().is_none(), "a revert must drop the stored cache baseline");
    assert_eq!(
        backend.status.lock().unwrap()["reason"],
        "context_changed",
        "the published status must change with the revert, not with the next turn"
    );
    actor.shutdown().await.unwrap();
}

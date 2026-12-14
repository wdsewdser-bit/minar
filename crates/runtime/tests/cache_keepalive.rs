use harness_runtime::{
    actor::{BoxFuture, ModelStream},
    cache_keepalive::*,
    *,
};
use harness_types::*;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
fn test_router_config(baseline_tier: Tier) -> TierRouterConfig {
    let agy = ProviderId("agy".to_string());
    let claude = ProviderId("claude".to_string());
    TierRouterConfig {
        session_id: SessionId("sess-test".to_string()),
        baseline_tier,
        tier_bindings: vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "gemini-flash".to_string(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "4h".to_string(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "opus".to_string(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "fable".to_string(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ],
        enabled_pool: vec![
            ModelPoolItem {
                provider_id: agy.clone(),
                model_id: "gemini-flash".to_string(),
                alias: "agy/flash".to_string(),
                default_thinking: ThinkingLevel::Off,
                supports_vision: false,
                context_window: 128_000,
                max_output_tokens: 8_192,
            },
            ModelPoolItem {
                provider_id: agy,
                model_id: "4h".to_string(),
                alias: "agy/4h".to_string(),
                default_thinking: ThinkingLevel::Medium,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude.clone(),
                model_id: "opus".to_string(),
                alias: "claude/opus".to_string(),
                default_thinking: ThinkingLevel::High,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude,
                model_id: "fable".to_string(),
                alias: "claude/fable".to_string(),
                default_thinking: ThinkingLevel::XHigh,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 32_768,
            },
        ],
    }
}
struct Mock {
    fake: FakeBackend,
    probes: Arc<AtomicUsize>,
    gate: Arc<Notify>,
    started: Arc<Notify>,
    hold: Arc<AtomicBool>,
    limit: u32,
    persisted: Arc<Mutex<Option<(PreparedRequest, String)>>>,
    status: Mutex<serde_json::Value>,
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
    fn run_step(
        &self,
        r: PreparedRequest,
        c: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
    fn cache_keepalive_policy(&self, _: &PreparedRequest) -> Option<Policy> {
        let mut s = Settings::default();
        s.max_idle_keepalives = self.limit;
        Some(s.resolve("mock", "m", "anthropic", None))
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
    fn cache_keepalive_status(&self, _: &SessionId, status: serde_json::Value) {
        *self.status.lock().unwrap() = status;
        self.status_updates.fetch_add(1, Ordering::SeqCst);
    }
    fn cache_keepalive(
        &self,
        _: PreparedRequest,
        _: CancellationToken,
    ) -> BoxFuture<Result<Probe, ProviderError>> {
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
            Ok(Probe {
                hit: Some(true),
                ..Default::default()
            })
        })
    }
}
fn spawn(b: Arc<Mock>) -> SessionActorHandle {
    spawn_with_clock(b, Arc::new(SystemClock))
}
fn spawn_with_clock(b: Arc<Mock>, clock: Arc<dyn Clock>) -> SessionActorHandle {
    SessionActorHandle::spawn(
        SessionActorConfig::new(
            SessionId::new("cache-test"),
            HarnessFeatures::ultra_saver(),
            test_router_config(Tier::Low),
        ).with_clock(clock),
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
    b.probe_errors.lock().unwrap().push_back(ProviderError::RateLimited {
        message: "HTTP 429".into(),
        retry_after_ms: Some(600_000),
    });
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
async fn actor_threshold_limit_reset_and_compaction() {
    let b = Arc::new(Mock::new(1));
    b.fake
        .push_scripts((0..3).map(|_| FakeStepScript::text_with_cache_read("OK", 8000)));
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
    a.notify_context_compacted().await.unwrap();
    advance(&a, 245).await;
    assert_eq!(b.probes.load(Ordering::SeqCst), 2);
    a.shutdown().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn no_probe_during_turn_or_after_ttl() {
    let b = Arc::new(Mock::new(3));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    b.fake.push_script(
        FakeStepScript::text_with_cache_read("OK", 8000)
            .with_barriers(entered.clone(), release.clone()),
    );
    let a = spawn(b.clone());
    let done = a
        .submit_turn_channel(TurnRequest::new("running"))
        .await
        .unwrap();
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
    b.fake
        .push_scripts((0..2).map(|_| FakeStepScript::text_with_cache_read("OK", 8000)));
    let clock = Arc::new(ManualClock::new(1_000));
    let a = spawn_with_clock(b.clone(), clock.clone());
    a.submit_turn(TurnRequest::new("real")).await.unwrap();
    // The actor can still be completing the turn when the caller gets its result.
    // Poll the actor to the next idle select before moving its one-second timer.
    a.snapshot().await.unwrap();
    clock.advance_ms(245_000);
    tokio::time::timeout(Duration::from_secs(3), b.started.notified()).await.unwrap();
    // The probe is held open on purpose; a user turn must not queue behind it.
    let outcome = tokio::time::timeout(Duration::from_secs(5), a.submit_turn(TurnRequest::new("queued")))
        .await
        .expect("user turn must not wait for the cache probe")
        .unwrap();
    assert_eq!(outcome.status, harness_types::events::RunStatus::Succeeded);
    assert_eq!(b.fake.recorded_requests().len(), 2);
    let snapshot = tokio::time::timeout(Duration::from_secs(3), a.snapshot()).await.unwrap().unwrap();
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
    tokio::time::timeout(deadline, a.notify_context_compacted()).await.unwrap().unwrap();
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
    a.notify_context_compacted().await.unwrap();
    a.submit_turn(TurnRequest::new("first")).await.unwrap();
    a.snapshot().await.unwrap();
    assert_ne!(b.status.lock().unwrap()["reason"], "configuration_changed");
    a.shutdown().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn zero_never_sends() {
    let b = Arc::new(Mock::new(0));
    b.fake
        .push_script(FakeStepScript::text_with_cache_read("OK", 8000));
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

use super::test_support::Fixture;
use super::*;
use harness_runtime::cache_keepalive::Settings;
use harness_types::{ChannelKind, TokenUsage, WireRequest};
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_settings_persist_and_reject_unknown_fields() {
    let f = Fixture::new();
    let r=f.service.registry.cache_keepalive_set(&f.admin,json!({"config":{"max_idle_keepalives":0,"providers":{"test":3600},"models":{"test":{"one":300}},"model_max_idle_keepalives":{"test":{"one":7}}}})).unwrap();
    assert_eq!(r["config"]["max_idle_keepalives"], 0);
    let restarted = f.restart();
    assert_eq!(restarted.registry.cache_keepalive_get()["config"]["models"]["test"]["one"], 300);
    assert!(f.service.registry.cache_keepalive_set(&f.admin, json!({"config":{"garbage":true}})).is_err());
    assert!(f.service.registry.cache_keepalive_set(&f.admin, json!({"config":{"max_idle_keepalives":-1}})).is_err());
    assert!(f
        .service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"provider_max_idle_keepalives":{"test":10001}}}))
        .is_err());
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn keepalive_event_metered_once_not_in_message_history() {
    let f = Fixture::new();
    let sid = f.create();
    let before: i64 = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT count(*) FROM message WHERE session_id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    let p = json!({"request_key":"probe1","provider":"test","model":"one","status":"succeeded","duration_ms":10,"usage":TokenUsage{cache_read_tokens:8000,cache_write_tokens:12,cache_write_known:true,output_tokens:1,..Default::default()},"ttl_secs":300,"ttl_source":"default","cost_usd":0.0001,"cost_basis":"provider_reported"});
    for _ in 0..2 {
        let sid = sid.clone();
        let p = p.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                harness_store::metering::project_event_in_tx(tx, &sid, "cache.keepalive", None, &p, 10000)
            })
            .unwrap();
    }
    f.service
        .store
        .read_with(|c| {
            assert_eq!(
                c.query_row("SELECT count(*) FROM usage WHERE purpose='cache_keepalive'", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                c.query_row("SELECT cache_read FROM usage WHERE purpose='cache_keepalive'", [], |r| r
                    .get::<_, i64>(0))?,
                8000
            );
            assert_eq!(
                c.query_row("SELECT count(*) FROM message WHERE session_id=?1", [sid], |r| r.get::<_, i64>(0))?,
                before
            );
            Ok(())
        })
        .unwrap();
}
#[harness_fixture_test::test(start_paused = true)]
async fn child_custom_provider_pauses_when_model_capability_ttl_changes() {
    let clock = Arc::new(harness_types::ManualClock::new(1_000));
    let f = Fixture::with_clock(clock.clone());
    let parent = f.create();
    let registry = &f.service.registry;
    registry.register(ProviderEntry {
        id: "account-agy".into(),
        kind: "responses".into(),
        base_url: "cli://mock".into(),
        models: vec!["4h".into()],
        has_key: true,
        provider: None,
    });
    let set_model_ttl = |ttl| {
        registry.set_config_model_overrides(BTreeMap::from([(
            "account-agy".into(),
            BTreeMap::from([(
                "4h".into(),
                harness_providers::ModelCapabilityOverride { default_cache_ttl_secs: Some(ttl), ..Default::default() },
            )]),
        )]));
    };
    set_model_ttl(600);
    let child = "test-child";
    registry.cache_keepalive.child_parents.lock().unwrap().insert(child.into(), parent);
    registry.child_cache_start(PreparedRequest {
        session_id: SessionId::new(child),
        run_id: RunId::new("r"),
        step_id: StepId::new("s"),
        provider_id: ProviderId::new("account-agy"),
        model_id: "4h".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 1,
    });
    registry.child_cache_usage(child, &TokenUsage { cache_read_tokens: 8000, ..Default::default() });
    assert!(registry.finish_child_cache(child));
    tokio::task::yield_now().await;
    let status = registry.cache_keepalive.status.lock().unwrap()[child].clone();
    assert!(status["reason"].is_null(), "{status}");
    assert_eq!(status["max_idle_keepalives"], 1);
    assert_eq!(status["ttl_secs"], 600);
    assert_eq!(status["next_at_ms"], 1_000 + harness_runtime::cache_keepalive::threshold_secs(600) * 1_000,);
    set_model_ttl(3600);
    clock.advance_ms(1_000);
    let reason = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let cur = registry.cache_keepalive.status.lock().unwrap()[child]["reason"].clone();
            if cur == "ttl_configuration_changed" {
                break cur;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(reason, "ttl_configuration_changed");
    f.shutdown().await;
}
fn probe_request(sid: &str, provider: &str) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new(sid),
        run_id: RunId::new("keeper-r"),
        step_id: StepId::new("keeper-s"),
        provider_id: ProviderId::new(provider),
        model_id: "gpt-test".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::High,
        quota_bucket_id: QuotaBucketId::new("chatgpt:subscription"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 100,
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_is_disabled_and_never_launches_probe_even_when_configured() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.registry.register(ProviderEntry {
        id: "my-agy".into(),
        kind: "agy".into(),
        base_url: "cli://mock".into(),
        models: vec![],
        has_key: true,
        provider: None,
    });
    f.service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"enabled":true,"providers":{"my-agy":300}}}))
        .unwrap();
    let req = probe_request(&sid, "my-agy");
    let p = f.service.registry.keeper_policy(&req);
    assert!(!p.enabled);
    assert!(p.blocked_reason.as_deref().unwrap().contains("AGY"));
    let result = f.service.registry.keeper_probe(req, CancellationToken::new()).await;
    assert!(result.unwrap_err().to_string().contains("keep-alive is off"));
}
struct KeeperRecorder {
    sent: Mutex<Vec<WireRequest>>,
    usage: Option<TokenUsage>,
    fail_after_usage: bool,
}
impl KeeperRecorder {
    fn new(usage: Option<TokenUsage>, fail_after_usage: bool) -> Arc<Self> {
        Arc::new(Self { sent: Mutex::new(Vec::new()), usage, fail_after_usage })
    }
}
impl RequestProvider for KeeperRecorder {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::native_api(3600)
    }
    fn prepare(&self, req: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
        let payload = json!({
            "model": req.model_id,
            "messages": [{"role":"user","content":"fixture"}],
            "max_tokens": req.max_output_tokens
        });
        Ok(WireRequest {
            request_key: req.step_id.to_string(),
            provider_id: req.provider_id,
            model_id: req.model_id,
            wire_hash: "fixture".into(),
            payload,
            without_pictures: None,
        })
    }
    fn start(
        &self,
        w: WireRequest,
        _: CancellationToken,
    ) -> harness_providers::BoxFuture<std::result::Result<harness_providers::ModelStream, ProviderError>> {
        self.sent.lock().unwrap().push(w);
        let mut events = vec![Ok(ModelEvent::TextDelta { text: "discard me".into() })];
        if let Some(usage) = self.usage.clone() {
            events.push(Ok(ModelEvent::Usage { usage }));
        }
        if self.fail_after_usage {
            events.push(Err(ProviderError::Transport {
                message: "fake probe failure after usage".into(),
                retryable: false,
            }));
        }
        Box::pin(async move { Ok(Box::pin(futures_util::stream::iter(events)) as harness_providers::ModelStream) })
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_chatgpt_replays_complete_prefix_one_token_without_history() {
    let f = Fixture::new();
    let sid = f.create();
    let recorder = KeeperRecorder::new(
        Some(TokenUsage { cache_read_tokens: 8000, output_tokens: 1, ..Default::default() }),
        false,
    );
    f.service.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "https://chatgpt.com/backend-api/codex/responses".into(),
        models: vec![],
        has_key: true,
        provider: Some(recorder.clone()),
    });
    let req = probe_request(&sid, "chatgpt");
    let p = f.service.registry.keeper_policy(&req);
    assert_eq!(p.ttl_secs, 3600);
    assert_eq!(p.max_idle, 1);
    assert!(p.cache_metrics_note.unwrap().contains("cache_write"));
    let payload = json!({"model":"gpt-test","instructions":"stable system","input":[{"role":"user","content":"first turn"},{"role":"assistant","content":"first answer"},{"role":"user","content":"latest question"}],"tools":[{"type":"function","name":"read","parameters":{"type":"object"}}],"reasoning":{"effort":"high"},"store":false,"prompt_cache_key":"stable-routing"});
    let wire = WireRequest {
        request_key: "stable-request-key".into(),
        provider_id: ProviderId::new("chatgpt"),
        model_id: "gpt-test".into(),
        wire_hash: "identity".into(),
        payload: payload.clone(),
        without_pictures: None,
    };
    let registry = &f.service.registry;
    let (_, registration) = registry.provider_registration("chatgpt").unwrap();
    registry.cache_keepalive.remember_native(sid.clone(), registration, wire);
    let before = f.events(&sid, "message.created").len();
    let probe = f.service.registry.keeper_probe(req, CancellationToken::new()).await.unwrap();
    assert_eq!(probe.hit, Some(true));
    let sent = recorder.sent.lock().unwrap()[0].payload.clone();
    assert_eq!(sent["max_output_tokens"], 1);
    let mut expected = payload;
    expected["max_output_tokens"] = json!(1);
    assert_eq!(sent, expected);
    assert_eq!(f.events(&sid, "message.created").len(), before);
    let events = f.events(&sid, "cache.keepalive");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["cache_outcome"], "warm_read");
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_keepalive_reports_observed_outcome_without_reinterpreting_legacy_hit() {
    let reported = |read, write| {
        Some(TokenUsage {
            cache_read_tokens: read,
            cache_write_tokens: write,
            cache_write_known: true,
            output_tokens: 1,
            ..Default::default()
        })
    };
    let cases = [
        ("partial_read", reported(100, 99_900), false, true),
        ("warm_read", reported(100_000, 0), false, true),
        ("cold_write", reported(0, 100_000), false, false),
        ("unknown", None, false, false),
        ("unknown", Some(TokenUsage { input_tokens: 100_000, ..Default::default() }), false, false),
        ("unknown", reported(100_000, 0), true, true),
    ];
    for (outcome, usage, fails, legacy_hit) in cases {
        let f = Fixture::new();
        let registry = &f.service.registry;
        let sid = f.create();
        let recorder = KeeperRecorder::new(usage.clone(), fails);
        let req = probe_request(&sid, "chatgpt");
        registry.register(ProviderEntry {
            id: "chatgpt".into(),
            kind: "chatgpt".into(),
            base_url: "https://invalid.example/unused-fake".into(),
            models: vec![],
            has_key: true,
            provider: Some(recorder.clone()),
        });
        let (_, registration) = registry.provider_registration("chatgpt").unwrap();
        registry.cache_keepalive.remember_native(
            sid.clone(),
            registration,
            WireRequest {
                request_key: "fake".into(),
                provider_id: req.provider_id.clone(),
                model_id: req.model_id.clone(),
                wire_hash: "fake".into(),
                payload: json!({"input":"unchanged fake prefix","max_output_tokens":1024}),
                without_pictures: None,
            },
        );
        let result = registry.keeper_probe(req, CancellationToken::new()).await;
        if fails {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap().hit, Some(legacy_hit));
        }
        let events = f.events(&sid, "cache.keepalive");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["status"], if fails { "failed" } else { "succeeded" });
        assert_eq!(events[0]["hit"], legacy_hit);
        assert_eq!(events[0]["cache_outcome"], outcome);
        assert_eq!(events[0]["usage"], json!(usage));
    }
}

const REVOKE_PROVIDER: &str = "keeper-revoke-fixture";
const REVOKE_OLD_URL: &str = "https://old.keeper-fixture.invalid";

fn register_revoke_fixture(registry: &ProviderRegistry, recorder: Arc<KeeperRecorder>) {
    registry.register(ProviderEntry {
        id: REVOKE_PROVIDER.into(),
        kind: "anthropic".into(),
        base_url: REVOKE_OLD_URL.into(),
        models: vec!["gpt-test".into()],
        has_key: true,
        provider: Some(recorder),
    });
}

fn configure_revoke_fixture(f: &Fixture) {
    let spec = harness_providers::catalog::ProviderConfig {
        id: REVOKE_PROVIDER.into(),
        kind: "anthropic".into(),
        base_url: REVOKE_OLD_URL.into(),
        api_key_env: String::new(),
        models: vec!["gpt-test".into()],
        ..Default::default()
    };
    let path = f._dir.path().join("keeper-revoke.json");
    std::fs::write(&path, json!({"providers":[spec]}).to_string()).unwrap();
    f.service.registry.configure_catalog(path, vec![spec]);
    f.service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"enabled":true,"providers":{(REVOKE_PROVIDER):300}}}))
        .unwrap();
}

async fn capture_real_wire(registry: &ProviderRegistry, sid: &str, tag: &str) -> PreparedRequest {
    let mut req = probe_request(sid, REVOKE_PROVIDER);
    req.run_id = RunId::new(format!("{sid}-{tag}-run"));
    req.step_id = StepId::new(format!("{sid}-{tag}-step"));
    req.thinking = ThinkingLevel::Off;
    let mut stream = registry.run_step(req.clone(), CancellationToken::new()).await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    // This fixture uses the real dispatch path without a session actor.
    // Settle that run before changing its route or starting the next turn.
    commit_event(
        &registry.dispatcher,
        sid,
        "run.finished",
        Some(req.run_id.as_str()),
        json!({"run_id":req.run_id,"status":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    req
}

fn assert_revoked(result: std::result::Result<harness_runtime::cache_keepalive::Probe, ProviderError>) {
    assert_eq!(
        result.unwrap_err(),
        ProviderError::CapabilityUnsupported {
            capability: harness_providers::claude_bridge::CACHE_PREFIX_CHANGED.into()
        }
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_delete_revokes_main_and_child_wires_and_unpolled_probes() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    configure_revoke_fixture(&f);
    let old = KeeperRecorder::new(
        Some(TokenUsage { cache_read_tokens: 8000, output_tokens: 1, ..Default::default() }),
        false,
    );
    register_revoke_fixture(registry, old.clone());

    let parent = f.create();
    let child = f
        .service
        .session_create(
            &f.admin,
            test_support::command("create-keeper-revoke-child", json!({"workspace_id":"isolated"})),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    registry.cache_keepalive.child_parents.lock().unwrap().insert(child.clone(), parent.clone());
    let main_req = capture_real_wire(registry, &parent, "before-delete").await;
    let child_req = capture_real_wire(registry, &child, "before-delete").await;

    // Publishing the same live adapter does not invalidate a truly valid cache.
    register_revoke_fixture(registry, old.clone());
    for req in [&main_req, &child_req] {
        assert_eq!(registry.keeper_probe(req.clone(), CancellationToken::new()).await.unwrap().hit, Some(true));
    }
    let admitted_old_wire = old.prepare(child_req.clone()).unwrap();
    let (_, old_registration) = registry.provider_registration(REVOKE_PROVIDER).unwrap();
    let queued_main = registry.keeper_probe(main_req.clone(), CancellationToken::new());
    let queued_child = registry.keeper_probe(child_req.clone(), CancellationToken::new());
    assert_eq!(old.sent.lock().unwrap().len(), 4);

    let result =
        f.service.provider_delete(&f.admin, json!({"provider_id":REVOKE_PROVIDER, "force":true})).await.unwrap();
    assert_eq!(result["deleted"], true);
    // A real response finishing after deletion must not reinsert a stale wire.
    registry.cache_keepalive.remember_native(child.clone(), old_registration, admitted_old_wire);
    assert!(registry.cache_keepalive.native.lock().unwrap().is_empty());
    assert_revoked(queued_main.await);
    assert_revoked(queued_child.await);
    for req in [main_req, child_req] {
        assert_revoked(registry.keeper_probe(req, CancellationToken::new()).await);
    }
    assert_eq!(old.sent.lock().unwrap().len(), 4);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_save_revokes_before_discovery_and_needs_a_fresh_real_wire() {
    use axum::{
        routing::{get, post},
        Json, Router,
    };
    use std::sync::atomic::AtomicUsize;

    let f = Fixture::new();
    let registry = &f.service.registry;
    configure_revoke_fixture(&f);
    let old = KeeperRecorder::new(
        Some(TokenUsage { cache_read_tokens: 8000, output_tokens: 1, ..Default::default() }),
        false,
    );
    register_revoke_fixture(registry, old.clone());
    let sid = f.create();
    let req = capture_real_wire(registry, &sid, "before-save").await;
    let queued = registry.keeper_probe(req.clone(), CancellationToken::new());
    assert_eq!(old.sent.lock().unwrap().len(), 1);

    let checking = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let (health_started, health_release) = (checking.clone(), release.clone());
    let new_requests = requests.clone();
    let app = Router::new()
        .route("/v1/models", get(move || async move {
            health_started.notify_one();
            health_release.notified().await;
            Json(json!({"data":[{"id":"gpt-test"}]}))
        }))
        .route("/v1/messages", post(move || async move {
            new_requests.fetch_add(1, Ordering::SeqCst);
            ([("content-type", "text/event-stream")], concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture\",\"usage\":{\"cache_read_input_tokens\":8000}}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            ))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    const ENV: &str = "HARNESS_KEEPER_REVOKE_OFFLINE_FIXTURE_KEY";
    struct RemoveFixtureKey;
    impl Drop for RemoveFixtureKey {
        fn drop(&mut self) {
            std::env::remove_var(ENV);
        }
    }
    std::env::set_var(ENV, "fixture-only");
    let _env = RemoveFixtureKey;
    let service = f.service.clone();
    let admin = f.admin.clone();
    let the_new_url = url.clone();
    let saved = tokio::spawn(async move {
        service
            .provider_save(
                &admin,
                json!({"provider":{
                    "id": REVOKE_PROVIDER, "kind": "anthropic", "base_url": the_new_url,
                    "api_key_env": ENV, "models": ["gpt-test"]
                }}),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), checking.notified()).await.unwrap();
    // Discovery has not published a replacement yet, but the older adapter is already revoked.
    assert!(registry.cache_keepalive.native.lock().unwrap().is_empty());
    assert_revoked(queued.await);
    assert_revoked(registry.keeper_probe(req.clone(), CancellationToken::new()).await);
    assert_eq!(old.sent.lock().unwrap().len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    release.notify_one();
    assert_eq!(saved.await.unwrap().unwrap()["base_url"], url);

    assert_revoked(registry.keeper_probe(req, CancellationToken::new()).await);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let latest = capture_real_wire(registry, &sid, "after-save").await;
    assert_eq!(registry.keeper_probe(latest, CancellationToken::new()).await.unwrap().hit, Some(true));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(old.sent.lock().unwrap().len(), 1);

    server.abort();
    let _ = server.await;
}

#[test]
fn override_defaults_fixed_count() {
    let mut s = Settings::default();
    assert_eq!(s.max_idle_keepalives, 1);
    assert_eq!(s.subagent_max_idle_keepalives, 1);
    s.providers.insert("test".into(), 300);
    s.models.entry("test".into()).or_default().insert("one".into(), 3600);
    assert_eq!(s.resolve("test", "one", ChannelKind::Responses, None).ttl_secs, 3600);
    assert_eq!(s.resolve("test", "two", ChannelKind::Responses, None).ttl_source, "provider");
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn keepalive_interval_validation_and_persistence() {
    let f = Fixture::new();
    // Invalid < 30s
    let err =
        f.service.registry.cache_keepalive_set(&f.admin, json!({"config":{"keepalive_interval_secs":29}})).unwrap_err();
    assert!(err.message.contains("30"), "unexpected error: {}", err.message);

    // Invalid >= provider TTL
    let err2 = f
        .service
        .registry
        .cache_keepalive_set(
            &f.admin,
            json!({"config":{"providers":{"test":300},"provider_keepalive_intervals":{"test":300}}}),
        )
        .unwrap_err();
    assert!(err2.message.contains("TTL"), "unexpected error: {}", err2.message);

    // Valid persistence across restart
    let r = f
        .service
        .registry
        .cache_keepalive_set(
            &f.admin,
            json!({"config":{
                "keepalive_interval_secs": 120,
                "providers": {"test": 600},
                "provider_keepalive_intervals": {"test": 90},
                "model_keepalive_intervals": {"test": {"one": 45}}
            }}),
        )
        .unwrap();
    assert_eq!(r["config"]["keepalive_interval_secs"], 120);
    let restarted = f.restart();
    let cfg = restarted.registry.cache_keepalive_get();
    assert_eq!(cfg["config"]["keepalive_interval_secs"], 120);
    assert_eq!(cfg["config"]["provider_keepalive_intervals"]["test"], 90);
    assert_eq!(cfg["config"]["model_keepalive_intervals"]["test"]["one"], 45);
}
/// The view of a finished child shows why its keeper stopped. That must not grow with every child there ever was.
#[harness_fixture_test::test]
async fn the_states_of_stopped_keepers_do_not_pile_up() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    let publish = |id: &str, state: &str| registry.keeper_status(&SessionId::new(id), json!({"state":state}));
    publish("alive", "keeping_alive");
    for n in 0..5_000 {
        publish(&format!("child-{n}"), "stopped");
    }
    let states = registry.cache_keepalive.status.lock().unwrap();
    assert!(states.len() <= 1_000, "{} states", states.len());
    assert!(states.contains_key("alive") && states.contains_key("child-4999"));
}

fn child_request() -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("child-iv"),
        run_id: RunId::new("r"),
        step_id: StepId::new("s"),
        provider_id: ProviderId::new("test"),
        model_id: "one".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("test"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 1,
    }
}

/// The clock of a test moves at any moment, also while a keeper looks.
#[harness_fixture_test::test]
async fn a_keeper_does_not_sleep_through_a_step_of_the_clock() {
    let clock = Arc::new(harness_types::ManualClock::new(1_000));
    let f = Fixture::with_clock(clock.clone());
    let registry = &f.service.registry;
    registry.cache_keepalive_set(&f.admin, json!({"config":{"providers":{"test":600}}})).unwrap();
    registry.child_cache_start(child_request());
    registry.child_cache_usage("child-iv", &TokenUsage { cache_read_tokens: 8000, ..Default::default() });
    assert!(registry.finish_child_cache("child-iv"));
    // The look runs on another thread. The keeper hears of its end only when this one, the only one of the runtime, is
    // free again.
    tokio::task::yield_now().await;
    std::thread::sleep(Duration::from_millis(100));
    let state = || registry.cache_keepalive.status.lock().unwrap().remove("child-iv");
    assert!(state().is_some());
    clock.advance_ms(2_000);
    f.until("the next look at the cache", || state().is_some()).await;
    registry.stop_child_keepers();
}

#[harness_fixture_test::test(start_paused = true)]
async fn subagent_keeper_uses_custom_interval() {
    let clock = Arc::new(harness_types::ManualClock::new(1_000));
    let f = Fixture::with_clock(clock.clone());
    let registry = &f.service.registry;
    registry
        .cache_keepalive_set(
            &f.admin,
            json!({"config":{"providers":{"test":600},"provider_keepalive_intervals":{"test":75}}}),
        )
        .unwrap();
    let req = child_request();
    let p = registry.keeper_policy(&req);
    assert_eq!(p.effective_interval_secs(), 75);
    assert_eq!(p.interval_source, "provider");
    registry.child_cache_start(req.clone());
    registry.child_cache_usage("child-iv", &TokenUsage { cache_read_tokens: 8000, ..Default::default() });
    assert!(registry.finish_child_cache("child-iv"));
    tokio::task::yield_now().await;
    let status = registry.cache_keepalive.status.lock().unwrap().get("child-iv").cloned().unwrap();
    assert_eq!(status["interval_secs"], 75);
    assert_eq!(status["next_at_ms"], 76_000);
    registry.stop_child_keepers();
}

#[harness_fixture_test::test(start_paused = true)]
async fn subagent_cache_rollover_uses_only_the_latest_window_sample() {
    let f = Fixture::with_clock(Arc::new(harness_types::ManualClock::new(1_000)));
    let registry = &f.service.registry;
    let req = child_request();
    registry.child_cache_start(req);
    registry.child_cache_usage("child-iv", &TokenUsage { cache_read_tokens: 8000, ..Default::default() });
    // An in-turn native handoff must invalidate the old sample. Aggregate turn
    // usage includes the old window, so only a new per-request sample may seed it.
    registry.child_cache_new_window("child-iv");
    registry.child_cache_usage("child-iv", &TokenUsage { cache_read_tokens: 12_000, ..Default::default() });
    assert!(registry.cache_keepalive.children.lock().unwrap()["child-iv"].usage.is_none());
    registry.child_cache_request_usage("child-iv", 3000, 1000);
    registry.child_cache_usage("child-iv", &TokenUsage { cache_read_tokens: 15_000, ..Default::default() });
    let baselines = registry.cache_keepalive.children.lock().unwrap();
    let usage = baselines["child-iv"].usage.as_ref().unwrap();
    assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (3000, 1000));
    drop(baselines);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_cache_keepalive_restart_probe_expiry_and_child_quota() {
    let now = 10_000_000;
    let clock = Arc::new(harness_types::ManualClock::new(now));
    let f = Fixture::with_clock(clock.clone());
    let create = |id| {
        f.service.session_create(&f.admin, test_support::command(id, json!({"workspace_id":"isolated"}))).unwrap()
            ["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let due = create("keeper-due");
    let expired = create("keeper-expired");
    let child = create("keeper-child");
    let script = f._dir.path().join("cache-keeper-fixture.mjs");
    std::fs::write(&script, r#"
        import readline from 'node:readline';
        readline.createInterface({input:process.stdin}).on('line', line => {
          const {id,op,params} = JSON.parse(line);
          let result = {};
          if (op === 'initialize') result = {selfcheck:{sdk:{available:true},preferred_transport:'sdk'}};
          if (op === 'restore_cache_baseline' && params.recipe.model !== 'one') process.exit(2);
          if (op === 'cache_keepalive') result = {usage:{cache_read_input_tokens:8000,cache_creation_input_tokens:0,output_tokens:1},max_output_tokens:4};
          console.log(JSON.stringify({id,type:'response',ok:true,result}));
        });
    "#).unwrap();
    let profile = f._dir.path().join("claude-profile");
    let registry = &f.service.registry;
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        claude_config_dir: Some(profile.clone()),
        ..Default::default()
    })));
    registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    registry.cache_keepalive_set(&f.admin, json!({"config":{"max_idle_keepalives":2}})).unwrap();
    let parent = due.clone();
    let child_id = child.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET parent_session_id=?1 WHERE id=?2", (&parent,&child_id))?;
        tx.execute("INSERT INTO quota_notice(session_id,account,window,reset_at_ms) VALUES (?1,'claude:sdk','five_hour',?2)",
            (&child_id, now + 4_000_000))?;
        Ok(())
    }).unwrap();
    for (sid, native, age, count) in
        [(&due, "native-due", 3_119_000, 1), (&expired, "native-expired", 3_600_000, 3), (&child, "native-child", 0, 2)]
    {
        let session = f
            .service
            .store
            .read_with(|db| harness_store::queries::cache_keeper_session(db, sid, "claude-bridge"))
            .unwrap()
            .unwrap();
        let cwd = std::fs::canonicalize(&session.cwd).unwrap_or(session.cwd);
        let file =
            harness_providers::claude_bridge::resolve_claude_transcript_path(native, &cwd, Some(&profile)).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "fixture only").unwrap();
        let raw = json!({"backend":"claude-bridge","provider":"test","model":"one","tier":"med","thinking":"medium",
            "native":{"native_id":native,"channel":"sdk","recipe":{"model":"one","servers":[],"system_digest":"fixture","options_digest":"fixture","transcript_digest":"fixture"}},
            "ttl_secs":3600,"guard":session.guard,"keeper":{"started_ms":now-age,"prefix":8000,"count":count,"failures":0}}).to_string();
        let native_key = format!("provider_resume:claude-bridge:{sid}");
        let baseline_key = format!("cache_keepalive_baseline_v1:{sid}");
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO meta(key,value_json) VALUES (?1,?2),(?3,?4)",
                    (native_key, json!({"native_ref":native}).to_string(), baseline_key, raw),
                )?;
                Ok(())
            })
            .unwrap();
    }
    let restarted = f.restart();
    assert!(restarted.sessions.lock().unwrap().contains_key(&due));
    assert!(!restarted.sessions.lock().unwrap().contains_key(&child));
    let status = |id: &str| registry.cache_keepalive.status.lock().unwrap()[id].clone();
    assert_eq!(status(&due)["count"], 1);
    assert_eq!(status(&due)["next_at_ms"], now + 1000, "{}", status(&due));
    assert_eq!(status(&expired)["reason"], "ttl_expired");
    assert_eq!(status(&child)["state"], "keeping_alive");
    assert_eq!(status(&child)["quota_wake_in_secs"], 4090);
    tokio::task::yield_now().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while status(&due)["count"] != 2 {
            clock.advance_ms(1000);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status(&due)["failures"], 0);
    let saved = f
        .service
        .store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT json_extract(value_json,'$.keeper.count') FROM meta WHERE key=?1",
                [format!("cache_keepalive_baseline_v1:{due}")],
                |row| row.get::<_, u32>(0),
            )?)
        })
        .unwrap();
    assert_eq!(saved, 2);
    assert_eq!(status(&expired)["count"], 3);
    f.shutdown().await;
}

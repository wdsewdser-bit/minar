use super::w11_review_tests::Fixture;
use super::*;
use harness_runtime::cache_keepalive::Settings;
use harness_types::TokenUsage;
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_settings_persist_and_reject_unknown_fields() {
    let f = Fixture::new();
    let r=f.service.registry.cache_keepalive_set(&f.admin,json!({"config":{"max_idle_keepalives":0,"providers":{"test":3600},"models":{"test":{"one":300}},"model_max_idle_keepalives":{"test":{"one":7}}}})).unwrap();
    assert_eq!(r["config"]["max_idle_keepalives"], 0);
    let restarted = f.restart();
    assert_eq!(
        restarted.registry.cache_keepalive_get()["config"]["models"]["test"]["one"],
        300
    );
    assert!(f
        .service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"garbage":true}}))
        .is_err());
    assert!(f
        .service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"max_idle_keepalives":-1}}))
        .is_err());
    assert!(f
        .service
        .registry
        .cache_keepalive_set(
            &f.admin,
            json!({"config":{"provider_max_idle_keepalives":{"test":10001}}})
        )
        .is_err());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keepalive_event_metered_once_not_in_message_history() {
    let f = Fixture::new();
    let sid = f.create();
    let before: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM message WHERE session_id=?1",
                [&sid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let p = json!({"request_key":"probe1","provider":"test","model":"one","status":"succeeded","duration_ms":10,"usage":TokenUsage{cache_read_tokens:8000,cache_write_tokens:12,cache_write_known:true,output_tokens:1,..Default::default()},"ttl_secs":300,"ttl_source":"default","cost_usd":0.0001,"cost_basis":"provider_reported"});
    for _ in 0..2 {
        let sid = sid.clone();
        let p = p.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                harness_store::metering::project_event_in_tx(
                    tx,
                    &sid,
                    "cache.keepalive",
                    None,
                    &p,
                    10000,
                )
            })
            .unwrap();
    }
    f.service
        .store
        .read_with(|c| {
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM usage WHERE purpose='cache_keepalive'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                c.query_row(
                    "SELECT cache_read FROM usage WHERE purpose='cache_keepalive'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                8000
            );
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM message WHERE session_id=?1",
                    [sid],
                    |r| r.get::<_, i64>(0)
                )?,
                before
            );
            Ok(())
        })
        .unwrap();
}
#[tokio::test(start_paused = true)]
async fn child_custom_agy_id_estimates_prefix_and_pauses_when_ttl_changes() {
    let f = Fixture::new();
    let parent = f.create();
    let registry = &f.service.registry;
    registry.register(ProviderEntry {
        id: "account-agy".into(),
        kind: "agy".into(),
        base_url: "cli://mock".into(),
        models: vec!["4h".into()],
        has_key: true,
        provider: None,
    });
    let child = "test-child";
    registry
        .cache_keepalive
        .child_parents
        .lock()
        .unwrap()
        .insert(child.into(), parent);
    registry.child_cache_start(PreparedRequest {
        session_id: SessionId::new(child),
        run_id: RunId::new("r"),
        step_id: harness_types::StepId::new("s"),
        provider_id: ProviderId::new("account-agy"),
        model_id: "4h".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: harness_types::QuotaBucketId::new("agy:gemini"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 1,
    });
    registry.child_cache_usage(
        child,
        &TokenUsage {
            input_tokens: 8000,
            ..Default::default()
        },
    );
    assert!(registry.finish_child_cache(child));
    tokio::task::yield_now().await;
    let status = registry.cache_keepalive.status.lock().unwrap()[child].clone();
    assert!(status["reason"].is_null(), "{status}");
    assert_eq!(status["max_idle_keepalives"], 1);
    registry
        .cache_keepalive
        .settings
        .lock()
        .unwrap()
        .providers
        .insert("account-agy".into(), 3600);
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        registry.cache_keepalive.status.lock().unwrap()[child]["reason"],
        "ttl_configuration_changed"
    );
    registry.stop_child_keepers();
}
#[test]
fn override_defaults_fixed_count() {
    let mut s = Settings::default();
    s.providers.insert("test".into(), 300);
    s.models
        .entry("test".into())
        .or_default()
        .insert("one".into(), 3600);
    assert_eq!(s.resolve("test", "one", "responses", None).ttl_secs, 3600);
    assert_eq!(
        s.resolve("test", "two", "responses", None).ttl_source,
        "provider"
    );
}

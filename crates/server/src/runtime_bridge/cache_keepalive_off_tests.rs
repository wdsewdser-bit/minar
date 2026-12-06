use super::*;
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_protection_retains_normal_cache_ttl() {
    let f = super::w11_review_tests::Fixture::new();
    let sid = f.create();
    f.service
        .registry
        .cache_keepalive_set(&f.admin, json!({"config":{"providers":{"test":0}}}))
        .unwrap();
    let r = PreparedRequest {
        session_id: SessionId::new(sid),
        run_id: harness_types::RunId::new("r"),
        step_id: harness_types::StepId::new("s"),
        provider_id: ProviderId::new("test"),
        model_id: "one".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: harness_types::QuotaBucketId::new("q"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 1,
    };
    let p = f.service.registry.keeper_policy(&r);
    assert!(!p.enabled);
    assert_eq!(p.ttl_secs, 300);
}

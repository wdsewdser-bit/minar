use super::*;
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_fallback_never_removes_configured_or_saved_subscription_models() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let stored_sid = sid.clone();
    f.service.store.write_with(move|tx,_|{tx.execute("UPDATE session SET backend_id='test',model_id='claude-sonnet-5-5',settings_json=json_set(settings_json,'$.explicit_model','test/custom-saved-model') WHERE id=?1",[&sid])?;Ok(())}).unwrap();
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["claude-haiku-5-5".into()],
        has_key: true,
        provider: None,
    });
    let discovered = vec!["claude-fable-5-1".into(), "claude-haiku-5-5".into()];
    let allowed =
        f.service.registry.runtime_model_ids("test", "claude-bridge", &["configured-custom".into()], &discovered);
    for id in ["claude-sonnet-5-5", "custom-saved-model", "configured-custom", "claude-fable-5-1"] {
        assert!(allowed.iter().any(|m| m == id), "missing {id}");
    }
    assert!(!discovered.iter().any(|m| m == "claude-sonnet-5-5"));
    let pool = f.service.registry.available_models();
    assert!(pool.iter().any(|m| m.model_id == "custom-saved-model"));
    assert!(pool.iter().any(|m| m.model_id == "claude-sonnet-5-5"));
    assert!(f.restart().ensure_session(&stored_sid).is_ok());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_model_belongs_to_every_provider_whose_id_starts_its_name() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let explicit =
        "UPDATE session SET settings_json=json_set(settings_json,'$.explicit_model','team/a/custom') WHERE id=?1";
    f.service.store.write_with(move |tx, _| Ok(tx.execute(explicit, [&sid])?)).unwrap();
    let saved = f.service.registry.saved_models();
    let of = |provider| saved.of(provider).collect::<Vec<_>>();
    assert_eq!(of("team"), ["a/custom"]);
    assert_eq!(of("team/a"), ["custom"]);
    assert_eq!(of("tea"), [""; 0]);
}

#[harness_fixture_test::test]
async fn workbuddy_migration_only_changes_complete_old_machine_default() {
    for (thinking, fallback, expected) in
        [("off", false, "workbuddy"), ("high", false, "command"), ("off", true, "command")]
    {
        let f = super::w11_review_tests::Fixture::new();
        f.service.registry.configure_catalog(
            f._dir.path().join("config.json"),
            vec![harness_providers::catalog::ProviderConfig {
                id: "workbuddy".into(),
                kind: "chat_completions".into(),
                base_url: "http://127.0.0.1:8788/v1".into(),
                api_key_env: "UNSET_FIXTURE".into(),
                models: vec!["deepseek-v4.1-flash".into()],
                ..Default::default()
            }],
        );
        f.service.store.write_with(move|tx,_|{
   tx.execute("UPDATE tier_binding SET primary_provider_id='command',primary_model_id='deepseek/deepseek-v4.1-flash',default_thinking=?1,fallback_provider_id=?2,fallback_model_id=?3,fallback_thinking=?4 WHERE tier='low'",(thinking,if fallback{Some("custom")}else{None},if fallback{Some("custom-model")}else{None},if fallback{Some("high")}else{None}))?;
   tx.execute("INSERT INTO tier_binding SELECT 'project','custom-project',tier,primary_provider_id,primary_model_id,default_thinking,fallback_provider_id,fallback_model_id,fallback_thinking,updated_at_ms FROM tier_binding WHERE tier='low' AND scope='machine'",[])?;Ok(())
  }).unwrap();
        f.service.seed_tiers_if_empty().unwrap();
        let rows:Vec<(String,String,String,Option<String>)>=f.service.store.read_with(|c|{let mut q=c.prepare("SELECT scope,primary_provider_id,default_thinking,fallback_provider_id FROM tier_binding WHERE tier='low' ORDER BY scope")?;let rows=q.query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<Result<Vec<_>,_>>()?;Ok(rows)}).unwrap();
        assert_eq!(rows[0].1, expected);
        assert_eq!(rows[0].2, thinking);
        assert_eq!(rows[0].3.is_some(), fallback);
        assert_eq!(rows[1].1, "command");
        f.service.seed_tiers_if_empty().unwrap();
    }
}

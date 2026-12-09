use super::w11_review_tests::Fixture;
use super::*;
#[harness_fixture_test::test]
async fn chatgpt_credential_actions_require_manage_and_never_touch_vault_for_readers() {
    let f = Fixture::new();
    let mut reader = f.admin.clone();
    reader.scopes = vec![
        harness_types::DeviceScope::Read,
        harness_types::DeviceScope::Send,
    ];
    for method in [
        "chatgpt.status",
        "chatgpt.login",
        "chatgpt.import",
        "chatgpt.logout",
        "chatgpt.add",
        "chatgpt.switch",
        "chatgpt.delete",
    ] {
        let e = f
            .service
            .chatgpt_command(&reader, method, json!({"method":"device"}))
            .await
            .unwrap_err();
        assert_eq!(e.code, -32002);
    }
    assert_eq!(
        f.service
            .chatgpt_command(&f.admin, "chatgpt.login", json!({"method":"unrecognized"}))
            .await
            .unwrap_err()
            .code,
        -32602
    );
}
#[harness_fixture_test::test]
async fn builtin_chatgpt_cannot_be_replaced_with_custom_endpoint_and_quota_is_dynamic() {
    let f = Fixture::new();
    let path = f._dir.path().join("test-config.json");
    f.service.registry.configure_catalog(path.clone(), vec![]);
    let items = f.service.registry.catalog_list();
    let p = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "chatgpt")
        .unwrap();
    assert_eq!(p["kind"], "chatgpt");
    assert_eq!(p["base_url"], harness_providers::chatgpt::native::BASE_URL);
    let error=f.service.provider_save(&f.admin,json!({"provider":{"id":"chatgpt","kind":"responses","api_key_env":"KEY","base_url":"https://evil.test","models":[]}})).await.unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(!path.exists());
    f.service.registry.chatgpt.test_quota().lock().unwrap().observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":1,"limit_window_seconds":2592000,"reset_at":1900000000}}}),auth::now_ms());
    let usage = f.service.usage_get(json!({})).unwrap();
    let bucket = usage["quota_buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["provider_id"] == "chatgpt")
        .unwrap();
    assert_eq!(bucket["windows"][0]["window_minutes"], 43200);
    assert_eq!(bucket["windows"][0]["used_percent"], 1.0);
    assert_eq!(usage["unknown_fields"]["chatgpt"], false);
}
#[harness_fixture_test::test]
async fn chatgpt_rpc_methods_are_registered_dispatched_and_manage_scoped() {
    let f = Fixture::new();
    let allowlist = crate::auth::Allowlist::new(
        vec!["127.0.0.1:29999".into()],
        vec!["http://127.0.0.1:29999".into()],
    )
    .unwrap();
    let server = crate::Server::new(f.service.store.clone(), allowlist)
        .unwrap()
        .with_runtime(f.service.clone());
    let mut reader = f.admin.clone();
    reader.scopes = vec![harness_types::DeviceScope::Read];
    for method in [
        "chatgpt.status",
        "chatgpt.login",
        "chatgpt.import",
        "chatgpt.logout",
        "chatgpt.add",
        "chatgpt.switch",
        "chatgpt.delete",
    ] {
        assert_eq!(
            crate::rpc::dispatch(&server, &reader, method, json!({}))
                .await
                .unwrap_err()
                .code,
            -32002
        );
    }
    assert_eq!(
        crate::rpc::dispatch(
            &server,
            &f.admin,
            "chatgpt.login",
            json!({"method":"invalid"})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
}
#[harness_fixture_test::test]
async fn builtin_chatgpt_delete_returns_logout_guidance_without_modifying_catalog_or_tombstones() {
    let f = Fixture::new();
    let path = f._dir.path().join("protected-catalog.json");
    let original = r#"{"providers":[],"extra":"preserve"}"#;
    std::fs::write(&path, original).unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![]);
    for force in [false, true] {
        let error = f
            .service
            .provider_delete(&f.admin, json!({"provider_id":"chatgpt","force":force}))
            .await
            .unwrap_err();
        assert_eq!(error.code, -32019);
        assert_eq!(error.message, "BUILTIN_CHATGPT_PROVIDER_USE_CHATGPT_LOGOUT");
    }
    let error = f
        .service
        .registry
        .delete_catalog_provider("chatgpt")
        .unwrap_err();
    assert_eq!(error.message, "BUILTIN_CHATGPT_PROVIDER_USE_CHATGPT_LOGOUT");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!f.service.registry.provider_deleted("chatgpt"));
    assert_eq!(
        f.service.registry.catalog_list()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["provider_id"] == "chatgpt")
            .count(),
        1
    );
    let mut reader = f.admin.clone();
    reader.scopes = vec![harness_types::DeviceScope::Read];
    assert_eq!(
        f.service
            .provider_delete(&reader, json!({"provider_id":"chatgpt"}))
            .await
            .unwrap_err()
            .code,
        -32002
    );
}
#[harness_fixture_test::test]
async fn gpt_compatibility_aliases_derive_from_one_authoritative_dynamic_bucket() {
    let f = Fixture::new();
    let update = |windows: Value| {
        f.service
            .registry
            .chatgpt
            .test_quota()
            .lock()
            .unwrap()
            .observe_usage(&json!({"rate_limit":windows}), auth::now_ms())
    };
    update(
        json!({"primary_window":{"used_percent":1,"limit_window_seconds":2592000,"reset_at":1900000000}}),
    );
    let usage = f.service.usage_get(json!({})).unwrap();
    let buckets = usage["quota_buckets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["provider_id"] == "chatgpt")
        .collect::<Vec<_>>();
    assert_eq!(buckets.len(), 1);
    let gpt = buckets[0];
    assert_eq!(gpt["quota_bucket_id"], "gpt:subscription");
    assert_eq!(gpt["provider_class"], "gpt");
    assert_eq!(gpt["windows"][0]["window_minutes"], 43200);
    assert!(gpt["five_hour"]["used_percent"].is_null());
    assert!(gpt["weekly"]["used_percent"].is_null());
    assert!(gpt["unavailable_reason"].is_null());
    assert_eq!(usage["unknown_fields"]["chatgpt"], false);
    update(
        json!({"primary_window":{"used_percent":0,"limit_window_seconds":18000,"reset_at":1900000100},"secondary_window":{"used_percent":42,"limit_window_seconds":604800,"reset_at":1900000200}}),
    );
    let usage = f.service.usage_get(json!({})).unwrap();
    let gpt = usage["quota_buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["provider_id"] == "chatgpt")
        .unwrap();
    for (alias, minutes, used) in [("five_hour", 300, 0), ("weekly", 10080, 42)] {
        let window = gpt["windows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["window_minutes"] == minutes)
            .unwrap();
        assert_eq!(&gpt[alias], window);
        assert_eq!(gpt[alias]["used_percent"], used as f64);
    }
}

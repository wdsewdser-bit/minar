use super::*;

#[test]
fn shared_provider_key_respects_platform_and_decision_slots() {
    let shared = |name: &str| shared_provider_key(name, "DECISION_KEY", ["OTHER_KEY"].into_iter());
    for name in ["OTHER_KEY", "DECISION_KEY", "DECISION_KEY_2", "DECISION_KEY_32"] {
        assert!(shared(name), "{name}");
        assert_eq!(shared(&name.to_ascii_lowercase()), cfg!(windows), "{name}");
    }
    for name in ["DECISION_KEY_1", "DECISION_KEY_33", "DECISION_KEY_02", "OTHER_KEY_2"] {
        assert!(!shared(name), "{name}");
    }
    assert!(shared_provider_key("GEMINI_API_KEY_2", "", std::iter::empty()));
}
use harness_providers::catalog::{merge_agy_models, parse_agy_models_output};

#[test]
fn transient_check_failure_is_not_a_definite_outage() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
    registry.catalog.set_test_state(
        "agy",
        json!({"available":false,"transient":true,"reason":"The version check of AGY timed out"}),
    );
    assert_eq!(registry.catalog_available("agy"), Some(false));
    assert!(!registry.catalog_definitely_unavailable("agy"));
    registry.catalog.set_test_state("agy", json!({"available":false,"reason":"AGY has no credentials"}));
    assert!(registry.catalog_definitely_unavailable("agy"));
    registry.catalog.set_test_state("agy", json!({"available":true}));
    assert!(!registry.catalog_definitely_unavailable("agy"));
}

#[test]
fn a_provider_nobody_configured_is_a_definite_outage() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
    let configured = ProviderConfig { id: "configured".into(), kind: "chat_completions".into(), ..Default::default() };
    registry.configure_catalog(dir.path().join("config.json"), vec![configured]);
    assert!(registry.catalog_definitely_unavailable("deleted"));
    assert!(!registry.catalog_definitely_unavailable("configured"), "nobody has checked it yet");
}

#[tokio::test]
async fn account_bound_auth_failure_never_invalidates_entire_subscription_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let dispatcher = crate::replay::Dispatcher::new(store.clone()).unwrap();
    let registry = ProviderRegistry::new(dispatcher.clone());
    registry.configure_catalog(dir.path().join("fixture.json"), vec![]);
    let catalog = &registry.catalog;
    let state = json!({"provider_id":"chatgpt","available":true,"models":["current"]});
    catalog.set_chatgpt_state(state.clone());
    catalog.observe(
        "chatgpt",
        "",
        &Err(harness_types::ProviderError::AuthRequired { message: "a previously bound account expired".into() }),
        Some(&store),
        &dispatcher,
        "fixture",
    );
    assert_eq!(catalog.state_of("chatgpt"), Some(state));
    assert!(catalog.auth_failures.lock().unwrap().is_empty());
    assert_eq!(
        store
            .read_with(|db| Ok(db.query_row(
                "SELECT COUNT(*) FROM meta WHERE key='provider_auth:chatgpt'",
                [],
                |row| row.get::<_, i64>(0)
            )?))
            .unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_detection_cannot_publish_a_previous_provider_generation() {
    use axum::{routing::get, Json, Router};
    use std::time::Duration;
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
    let device = Device {
        id: "fixture".into(),
        label: "fixture".into(),
        scopes: vec![harness_types::DeviceScope::Manage],
        auth_revision: 1,
        created_at_ms: 1,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (started_server, release_server) = (started.clone(), release.clone());
    let old_endpoint = Router::new().route(
        "/v1/models",
        get(move || async move {
            started_server.notify_one();
            release_server.notified().await;
            Json(json!({"data":[{"id":"old-model"}]}))
        }),
    );
    let new_endpoint = Router::new().route(
        "/v1/models",
        get(|headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["x-api-key"], "catalog-race-fixture-key");
            Json(json!({"data":[{"id":"new-model"}]}))
        }),
    );
    let mut servers = Vec::new();
    let mut urls = Vec::new();
    for router in [old_endpoint, new_endpoint] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        urls.push(format!("http://{}", listener.local_addr().unwrap()));
        servers.push(tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }));
    }
    let key = "HARNESS_FIXTURE_GENERATION_RACE_KEY";
    std::env::set_var(key, "catalog-race-fixture-key");
    let mut spec = ProviderConfig {
        id: "example".into(),
        kind: "responses".into(),
        base_url: urls[0].clone(),
        api_key_env: key.into(),
        models: vec![],
        ..Default::default()
    };
    registry.configure_catalog(path.clone(), vec![spec.clone()]);
    let pending = tokio::spawn({
        let registry = registry.clone();
        async move { registry.recheck_provider("example").await }
    });
    tokio::time::timeout(Duration::from_secs(30), started.notified()).await.unwrap();
    spec.base_url = urls[1].clone();
    spec.kind = "anthropic".into();
    let saved = registry.provider_save(&device, json!({"provider":spec})).await.unwrap();
    assert_eq!(saved["models"], json!(["new-model"]));
    let adapter = registry.get_provider("example").unwrap().provider.unwrap();
    release.notify_one();
    assert_eq!(pending.await.unwrap().unwrap(), saved);
    let live = registry.get_provider("example").unwrap();
    assert_eq!(live.base_url, urls[1]);
    assert_eq!(live.kind, "anthropic");
    assert!(Arc::ptr_eq(&live.provider.unwrap(), &adapter));
    assert_eq!(registry.catalog_list()["items"][0]["models"], json!(["new-model"]));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["providers"][0]["base_url"], urls[1]);
    assert_eq!(saved["providers"][0]["kind"], "anthropic");
    std::env::remove_var(key);
    for job in servers {
        job.abort();
        let _ = job.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_models_and_extra_body_persist_survive_recheck_and_validate() {
    use axum::{routing::get, Json, Router};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
    let device = Device {
        id: "fixture".into(),
        label: "fixture".into(),
        scopes: vec![harness_types::DeviceScope::Manage],
        auth_revision: 1,
        created_at_ms: 1,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    let app = Router::new().route("/v1/models", get(|| async { Json(json!({"data":[{"id":"api-a"}]})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let key = "HARNESS_FIXTURE_CUSTOM_MODELS_KEY";
    std::env::set_var(key, "custom-models-fixture-key");
    registry.configure_catalog(path.clone(), vec![]);
    let provider = json!({
        "id":"or","kind":"responses","base_url":url,"api_key_env":key,
        "custom_models":["@preset/dsk","deepseek/deepseek-v4:floor"],
        "extra_body":{"provider":{"order":["fireworks"],"allow_fallbacks":false}},
        "model_extra_body":{"@preset/dsk":{"service_tier":"flex"}}
    });
    let saved = registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
    let models = |r: &ProviderRegistry| r.get_provider("or").unwrap().models;
    for m in ["api-a", "@preset/dsk", "deepseek/deepseek-v4:floor"] {
        assert!(models(&registry).contains(&m.to_owned()), "{m}");
    }
    assert!(saved["models"].as_array().unwrap().contains(&json!("@preset/dsk")));
    registry.recheck_provider("or").await.unwrap();
    registry.check_provider("or").await.unwrap();
    assert!(models(&registry).contains(&"@preset/dsk".to_owned()));
    let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["providers"][0]["custom_models"], json!(["@preset/dsk", "deepseek/deepseek-v4:floor"]));
    assert_eq!(file["providers"][0]["extra_body"]["provider"]["order"], json!(["fireworks"]));
    assert_eq!(file["providers"][0]["model_extra_body"]["@preset/dsk"]["service_tier"], "flex");
    // Validation: non-object body, protected key, bad ids.
    for bad in [
        json!({"extra_body":[1]}),
        json!({"extra_body":{"tools":[]}}),
        json!({"model_extra_body":{"m":{"stream":false}}}),
        json!({"custom_models":["a b"]}),
        json!({"custom_models":["x".repeat(201)]}),
        json!({"custom_models":[""]}),
    ] {
        let mut p = provider.clone();
        for (k, v) in bad.as_object().unwrap() {
            p[k] = v.clone();
        }
        assert!(registry.provider_save(&device, json!({"provider":p})).await.is_err(), "{bad}");
    }
    std::env::remove_var(key);
    server.abort();
}

#[test]
fn runtime_model_ids_does_not_take_the_specs_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
    registry.configure_catalog(dir.path().join("config.json"), vec![]);
    // Startup primes the ChatGPT route while holding specs; this must not self-deadlock.
    let _held = registry.catalog.specs.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let r = registry.clone();
    std::thread::spawn(move || {
        let _ = tx.send(r.runtime_model_ids("chatgpt", "chatgpt", &[], &[]));
    });
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "runtime_model_ids blocked on the specs lock");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_off_never_requests_models_and_lists_only_custom() {
    use axum::{routing::get, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
    let device = Device {
        id: "fixture".into(),
        label: "fixture".into(),
        scopes: vec![harness_types::DeviceScope::Manage],
        auth_revision: 1,
        created_at_ms: 1,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let app = Router::new().route(
        "/v1/models",
        get(move || {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":[{"id":"api-a"},{"id":"api-b"}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let key = "HARNESS_FIXTURE_NO_DISCOVER_KEY";
    std::env::set_var(key, "no-discover-fixture-key");
    registry.configure_catalog(path.clone(), vec![]);
    let mut provider =
        json!({"id":"or","kind":"responses","base_url":url,"api_key_env":key,"custom_models":["@preset/dsk"]});
    // Discovery on: api models are listed.
    registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
    assert!(hits.load(Ordering::SeqCst) >= 1);
    let models = |r: &ProviderRegistry| {
        let mut m = r.get_provider("or").unwrap().models;
        m.sort();
        m
    };
    assert_eq!(models(&registry), vec!["@preset/dsk", "api-a", "api-b"]);
    // Turn discovery off: cached models disappear and /models is never hit again.
    provider["discover_models"] = json!(false);
    let before = hits.load(Ordering::SeqCst);
    let saved = registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
    registry.recheck_provider("or").await.unwrap();
    registry.check_provider("or").await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), before);
    assert_eq!(models(&registry), vec!["@preset/dsk"]);
    assert_eq!(saved["models"], json!(["@preset/dsk"]));
    assert_eq!(saved["available"], true);
    assert_eq!(registry.catalog_list()["items"][0]["models"], json!(["@preset/dsk"]));
    let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["providers"][0]["discover_models"], false);
    // Nothing usable left: rejected.
    provider["custom_models"] = json!([]);
    assert!(registry.provider_save(&device, json!({"provider":provider})).await.is_err());
    std::env::remove_var(key);
    server.abort();
}

#[test]
fn agy_merge_and_persist_updates_config_json_and_preserves_existing_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let agy = ProviderConfig {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "agy://cli".into(),
        api_key_env: String::new(),
        models: vec!["gemini-4-hydrogen-low".into(), "gemini-4-argon-low".into()],
        ..Default::default()
    };
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&json!({ "providers": [agy] })).unwrap()).unwrap();

    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let dispatcher = crate::replay::Dispatcher::new(store).unwrap();
    let registry = ProviderRegistry::new(dispatcher);
    registry.configure_catalog(cfg_path.clone(), vec![agy.clone()]);

    // 1. 假 agy models 输出：仅保留 gemini-4-* 并合并持久化 / Fake agy models output merges & persists gemini-4-* only.
    let fake_output = "gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-argon-medium	Gemini 4 Argon (Medium)
gemini-3.8-flash-high	Gemini 3.8 Flash (High)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
";
    let discovered = parse_agy_models_output(fake_output);
    let merged = merge_agy_models(&agy.models, &discovered);
    {
        let mut save = registry.catalog.save_lock.lock().unwrap();
        registry.persist_provider_models_locked("agy", &merged).unwrap();
        save.advance("agy");
    }

    let saved: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    let saved_models: Vec<String> = serde_json::from_value(saved["providers"][0]["models"].clone()).unwrap();
    assert!(saved_models.iter().all(|id| !id.starts_with("gemini-4-argon-")));
    assert_eq!(saved_models, vec!["gemini-4-hydrogen-low", "gemini-4-neon-high", "gemini-4-carbon-medium",]);

    // 2. 失败（解析为空）时不调用 persist_provider_models，现有列表不清空 / Failure does not clear existing list.
    let empty = parse_agy_models_output(
        "claude-opus-5-5-low	Claude
",
    );
    assert!(empty.is_empty());
    let after_fail: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    let after_models: Vec<String> = serde_json::from_value(after_fail["providers"][0]["models"].clone()).unwrap();
    assert_eq!(after_models, saved_models);
}

#[test]
fn foreign_saved_model_only_drops_claude_on_chatgpt() {
    assert!(foreign_saved_model("chatgpt", "claude-opus-5-5"));
    assert!(!foreign_saved_model("chatgpt", "gpt-6.3-astra"));
    assert!(!foreign_saved_model("responses", "claude-opus-5-5"));
    assert!(!foreign_saved_model("claude-bridge", "claude-opus-5-5"));
}

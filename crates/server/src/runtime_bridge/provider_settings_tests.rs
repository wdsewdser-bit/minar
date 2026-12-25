//! Keys and models of the providers, and a provider that refuses the key.

use super::test_support::{command, Fixture};
use super::*;

/// The settings of one session cannot be read. That session keeps its models, the others get the new ones.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_broken_session_does_not_keep_the_others_from_new_models() {
    let f = Fixture::new();
    let create = |id: &str| {
        let created = f.service.session_create(&f.admin, command(id, json!({"workspace_id":"isolated"}))).unwrap();
        created["session_id"].as_str().unwrap().to_owned()
    };
    let broken = create("broken");
    let sound: Vec<String> = (0..6).map(|n| create(&format!("sound-{n}"))).collect();
    for sid in sound.iter().chain([&broken]) {
        f.service.ensure_session(sid).unwrap();
    }
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE session SET settings_json='{\"explicit_model\":7}' WHERE id=?1", [&broken])?;
            tx.execute("UPDATE tier_binding SET primary_model_id='two'", [])?;
            Ok(())
        })
        .unwrap();

    f.service.refresh_catalog_sessions().await;

    for sid in &sound {
        let snapshot = f.service.ensure_session(sid).unwrap().snapshot().await.unwrap();
        assert_eq!(snapshot.baseline.model_id, "two");
    }
}

// Uses only fixture keys in an isolated config-path namespace, never real credentials.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_direct_key_is_write_only_persistent_replaceable_and_deleted() {
    use axum::{routing::get, Json, Router};
    use harness_providers::key_store::ProviderKeySlot;
    let f = Fixture::new();
    let path = f._dir.path().join("provider-fixture.json");
    let registry = &f.service.registry;
    registry.configure_catalog(path.clone(), vec![]);
    let slot = ProviderKeySlot::new(&path, "fixture").unwrap();
    assert!(slot.load().unwrap().is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(|headers: axum::http::HeaderMap| async move {
            let name = match headers["authorization"].to_str().unwrap() {
                "Bearer sk-fixture-first" => "first",
                "Bearer sk-fixture-second" => "second",
                _ => panic!("unexpected credential"),
            };
            Json(json!({"data":[{"id":name},{"id":"sk-fixture-first".replace("first", name)}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let save = |key: &str, env: &str| {
        json!({"provider":{
            "id":"fixture","kind":"responses","base_url":url,"api_key":key,"api_key_env":env
        }})
    };
    for (key, expected) in [("sk-fixture-first", "first"), ("", "first"), ("sk-fixture-second", "second")] {
        let state = f.service.provider_save(&f.admin, save(key, "")).await.unwrap();
        assert_eq!(state["key_source"], "direct");
        assert_eq!(state["key_set"], true);
        assert!(!state.to_string().contains("sk-fixture-"));
        assert_eq!(state["models"], json!([expected]));
        assert!(!registry.catalog_list().to_string().contains("sk-fixture-"));
        let config = std::fs::read_to_string(&path).unwrap();
        assert!(!config.contains("sk-fixture-"));
        let value: Value = serde_json::from_str(&config).unwrap();
        registry.configure_catalog(path.clone(), serde_json::from_value(value["providers"].clone()).unwrap());
        assert!(registry.get_provider("fixture").unwrap().provider.is_some());
        assert_eq!(registry.check_provider("fixture").await.unwrap()["models"], json!([expected]));
    }
    let state = f.service.provider_save(&f.admin, save("", "HARNESS_UNSET_DIRECT_FIXTURE")).await.unwrap();
    assert_eq!(state["key_source"], "env");
    assert_eq!(state["key_set"], false);
    assert!(slot.load().unwrap().is_none());
    f.service.provider_save(&f.admin, save("sk-fixture-first", "")).await.unwrap();
    f.service.provider_delete(&f.admin, json!({"provider_id":"fixture", "force":true})).await.unwrap();
    assert!(slot.load().unwrap().is_none());
    server.abort();
}

// Manage authorization and environment references remain unchanged.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_save_requires_manage_preserves_config_and_checks_immediately() {
    let clock = Arc::new(harness_types::ManualClock::new(1_000));
    let f = Fixture::with_clock(clock.clone());
    let path = f._dir.path().join("config.json");
    std::fs::write(&path, r#"{"schema_version":16,"lan":{"enabled":true,"addresses":["10.0.0.2"]},"extra":"keep"}"#)
        .unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![]);
    let params = json!({"provider":{"id":"fixture","kind":"chat_completions","base_url":"http://127.0.0.1:1/v1","api_key_env":"HARNESS_KEY_W16D_UNSET","models":["fixture-flash"]}});
    let mut guest = f.admin.clone();
    guest.scopes = vec![harness_types::DeviceScope::Read];
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(f.service.provider_save(&guest, params.clone()).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    clock.advance_ms(250);
    let state = f.service.provider_save(&f.admin, params).await.unwrap();
    assert_eq!(state["available"], false);
    assert!(state["reason"].as_str().unwrap().contains("HARNESS_KEY_W16D_UNSET"));
    assert_eq!(state["checked_at_ms"], 1_250);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["extra"], "keep");
    assert_eq!(saved["lan"]["addresses"][0], "10.0.0.2");
    assert_eq!(saved["providers"][0]["api_key_env"], "HARNESS_KEY_W16D_UNSET");
    assert!(saved["providers"][0].get("api_key").is_none());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_file_that_the_settings_page_creates_leaves_its_version_to_the_next_start() {
    let f = Fixture::new();
    let provider = json!({"id":"fixture","kind":"chat_completions","base_url":"http://127.0.0.1:1/v1","api_key_env":"HARNESS_KEY_W16D_UNSET","models":["fixture-flash"]});
    for name in ["provider", "decision"] {
        let path = f._dir.path().join(name).join("config.json");
        f.service.registry.configure_catalog(path.clone(), vec![]);
        if name == "provider" {
            f.service.provider_save(&f.admin, json!({ "provider": provider })).await.unwrap();
        } else {
            f.service.registry.decision_set(&f.admin, json!({"config":{"prefetch_backend":"low"}})).unwrap();
        }
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved["providers"].is_array() || saved["decision_api"].is_object());
        assert_eq!(saved["schema_version"], Value::Null);
    }
}

/// Reads all of a request and returns its head. Linux resets a connection that is closed before everything was read,
/// and the client loses the answer.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(stream);
    let (mut head, mut length) = (String::new(), 0);
    while !head.ends_with("\r\n\r\n") {
        let line = head.len();
        assert!(reader.read_line(&mut head).unwrap() > 0, "the request ends in its head: {head}");
        if let Some(value) = head[line..].to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
    head
}

// Successful model discovery is not chat authorization; 401 disables selection, recheck returns to unverified without chat probes.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_auth_failure_disables_provider_and_recheck_only_fetches_models() {
    use std::io::Write;
    let f = Fixture::new();
    let sid = f.create();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            assert!(read_request(&mut s).starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"flash"}]}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                .unwrap();
        }
    });
    let p = harness_providers::catalog::ProviderConfig {
        id: "command".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://{addr}/v1"),
        api_key_env: "PATH".into(),
        models: vec![],
        ..Default::default()
    };
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"), vec![p]);
    let checked = f.service.registry.check_provider("command").await.unwrap();
    assert_eq!(checked["connectivity"], "reachable");
    assert_eq!(checked["conversation_status"], "unverified");
    let fingerprint = f.service.registry.catalog.fingerprint("command");
    f.service.registry.catalog.observe(
        "command",
        &fingerprint,
        &Err(ProviderError::AuthRequired { message: "HTTP 401: expired key".into() }),
        Some(&f.service.store),
        &f.service.dispatcher,
        &sid,
    );
    let disabled = f.service.registry.catalog_list()["items"][0].clone();
    assert_eq!(disabled["available"], false);
    assert_eq!(disabled["conversation_status"], "auth_invalid");
    assert!(disabled["reason"].as_str().unwrap().contains("command"));
    assert!(disabled["reason"].as_str().unwrap().contains("check again"));
    assert!(f.events(&sid, "provider.warning").iter().any(|v| v["code"] == "PROVIDER_AUTH_INVALID"));
    let restored = f.service.registry.recheck_provider("command").await.unwrap();
    assert_eq!(restored["available"], true);
    assert_eq!(restored["connectivity"], "reachable");
    assert_eq!(restored["conversation_status"], "unverified");
    worker.join().unwrap();
}

// AGY 和 Claude 靠账号登录，没有密钥：一次登录失效不能写成“密钥过期”，也不能把整个供应商一直停用。
// AGY and Claude sign in with an account: one failed sign-in is not an expired key and must not disable the provider for good.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_out_account_is_reported_as_such_and_does_not_disable_its_provider() {
    let f = Fixture::new();
    let sid = f.create();
    let login = |id: &str, kind: &str| harness_providers::catalog::ProviderConfig {
        id: id.into(),
        kind: kind.into(),
        ..Default::default()
    };
    f.service.registry.configure_catalog(
        f._dir.path().join("catalog.json"),
        vec![login("agy", "agy"), login("claude-bridge", "claude-bridge")],
    );
    let catalog = &f.service.registry.catalog;
    for id in ["agy", "claude-bridge"] {
        let ready = json!({"provider_id": id, "available": true, "conversation_status": "ready"});
        catalog.set_test_state(id, ready.clone());
        catalog.observe(
            id,
            &catalog.fingerprint(id),
            &Err(ProviderError::AuthRequired { message: "please sign in again".into() }),
            Some(&f.service.store),
            &f.service.dispatcher,
            &sid,
        );
        assert_eq!(catalog.state_of(id), Some(ready), "{id}");
        let warnings = f.events(&sid, "provider.warning");
        let warning = warnings.iter().find(|v| v["provider_id"] == id).expect("a warning");
        assert_eq!(warning["code"], "PROVIDER_AUTH_INVALID");
        let message = warning["message"].as_str().unwrap();
        assert!(message.contains("please sign in again") && !message.contains("the key"), "{message}");
    }
    let stuck: i64 = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM meta WHERE key LIKE 'provider_auth:%'", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(stuck, 0, "nothing is left behind that a new sign-in would not clear");
}

// 原生 HTTP 401 必须经实际发送路径反馈，不仅是状态辅助函数 / Exercise auth feedback through a real native HTTP request.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_http_401_preserves_input_and_marks_provider_auth_invalid() {
    use std::io::Write;
    let f = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done, done_rx) = oneshot::channel();
    let worker = std::thread::spawn(move || {
        for step in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            let request = read_request(&mut s);
            let (status, body) = if step == 0 {
                assert!(request.starts_with("GET /v1/models "));
                ("200 OK", r#"{"data":[{"id":"one"}]}"#)
            } else {
                assert!(request.starts_with("POST /v1/chat/completions "));
                ("401 Unauthorized", r#"{"error":{"message":"API key expired"}}"#)
            };
            write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                .unwrap();
        }
        let _ = done.send(());
    });
    let provider = harness_providers::catalog::ProviderConfig {
        id: "test".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://{addr}/v1"),
        api_key_env: "PATH".into(),
        models: vec!["one".into()],
        ..Default::default()
    };
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"), vec![provider]);
    f.service.registry.check_provider("test").await.unwrap();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            command(
                "auth-401-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"preserve my message"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    if let Err(error) = tokio::time::timeout(Duration::from_secs(10), done_rx).await {
        let recent = f.service.store.list_events(&sid, 0, 1000).unwrap();
        let statuses: Vec<_> = recent
            .iter()
            .filter(|e| e.event_type.contains("error") || e.event_type.contains("finished"))
            .map(|e| (&e.event_type, &e.payload_json))
            .collect();
        panic!("native HTTP request did not finish: {error}; statuses={statuses:?}");
    }
    worker.join().unwrap();
    assert_eq!(f.events(&sid, "run.finished").last().unwrap()["status"], "failed");
    assert_eq!(f.events(&sid, "input.enqueued")[0]["text"], "preserve my message");
    let state = f.service.registry.catalog_list()["items"][0].clone();
    assert_eq!(state["available"], false);
    assert_eq!(state["conversation_status"], "auth_invalid");
    assert!(state["last_error"].as_str().unwrap().contains("expired"));
}
